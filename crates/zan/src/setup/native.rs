//! zan's own answer to `lake setup-file`, with no run of Lake (issue #3).
//!
//! This path is on by default only for the toolchain tags in
//! [`ENABLED_TAGS`]. [`MODE`] changes this:
//!
//! - `off`: zan does not compute an answer.
//! - `check`: zan computes its answer, then runs Lake as before, gives the
//!   answer of Lake, and compares the two: stdout byte for byte and the
//!   exit code. zan tells the result on stderr with
//!   `ZAN_DEBUG_SETUP_FILE`, and when the answers differ it always writes
//!   one line on stderr and keeps both answers in
//!   `.lake/zan/setup-file-native`.
//! - `on`: zan computes its answer each time and gives it if it has one.
//!   Else it uses the record, then Lake.
//!
//! With no value, the path is on only for the toolchain tags in
//! [`ENABLED_TAGS`], and only when there is no valid record. zan then
//! records its answer. A tag goes into that list only after replayed
//! requests gave the same answers as the real Lake of that tag, with no
//! difference, over many files and edited states (see [`ENABLED_TAGS`]).
//!
//! zan gives an answer only when it can show that Lake would build nothing
//! and write nothing, and that it knows each input of the answer. In all
//! other cases it declines, and Lake runs. A wrong answer is worse than a
//! slow one, so zan declines on anything that it does not model:
//!
//! - a toolchain whose rules were not compared with its Lake
//!   ([`setup::CHECKED_TAGS`] and [`Epoch::for_tag`]);
//! - with no [`MODE`], a toolchain whose probe is not built yet: zan does
//!   not compile it while the editor waits;
//! - a variable of Lake or Lean in the environment that zan does not know
//!   (as `LAKE_INVALID_CONFIG`), a toolchain variable that names another
//!   toolchain, and a configuration file of Lake (`~/.lake/config.toml`);
//! - a header that is not exactly the JSON of the language server, or a
//!   file whose header zan cannot parse;
//! - a workspace that Lake would change: a manifest that is out of date, a
//!   dependency whose checkout is not at the revision of the manifest, a
//!   path dependency, a package directory that is a symbolic link, a
//!   dependency that Lake would download;
//! - Lake's artifact cache, custom targets, `extraDepTargets`, `needs`,
//!   shared libraries, precompiled modules, `moreServerOptions`, a build
//!   type other than `release`, and directory settings with `.`, `..` or
//!   an empty part;
//! - a file that is not in a library of the workspace, or that is the
//!   root of an executable;
//! - an imported module that Lake would build, restore or check in
//!   another way, or whose trace zan cannot know (the `Action` of
//!   `zan_trace` must be `UpToDate`, with the same trace as on the disk);
//! - a module that more than one package has;
//! - a file of the answer that changed in the [`RACY`](super::RACY)
//!   seconds before the request, or while zan computed the answer.
//!
//! Lake takes no lock when it answers `lake setup-file`: another `lake
//! build` can write the same files at the same time. So the stats of the
//! files of the answer are the only protection against a change while zan
//! reads them. zan stats each file after it computed the answer, and again
//! after it wrote the answer in memory, and declines if a stat changed or
//! if a time is after the start of the request, or less than
//! [`RACY`](super::RACY) before it.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
use zan_imports::{Name, Part};
use zan_manifest::{OVERRIDES_FILE, Source};
use zan_trace::setup::{self, Found, Header, Level, ModuleOutputs, ModuleSetup, Outputs};
use zan_trace::{Action, Class, Epoch, KnownDep, Report, Target, Unknown};

use super::{Header as Given, Request, Stat};
use crate::proxy::Prepared;
use crate::update::Prober;

/// The variable that selects the native path: `off`, `check` or `on`.
/// Lake does not read it, so it is not part of the key of a record.
pub(crate) const MODE: &str = "ZAN_SETUP_FILE_NATIVE";

/// The toolchain tags for which the native path is on by default. Before a
/// tag goes in, `zan-dev replay-setup-file` in `check` mode, on the commit
/// that enables it, must give for that tag:
///
/// - at least 10,000 native answers with the same bytes as its real Lake,
///   and no answer that differs;
/// - same answers for at least 2,000 distinct files and 1,000 edited
///   pairs, from the records of the replay. An edited pair is a distinct
///   (content, file) pair with a content of the project other than the
///   first one. A touch or a rebuild changes no content, so it does not
///   make a pair edited: the report shows those pairs on their own;
/// - same answers in at least 7 projects, with Mathlib as the root project,
///   so that the files of Mathlib itself are edited.
///
/// Many answers for a few files in a few states are weak evidence, so the
/// count of same answers alone is not enough. The decline rate of each
/// project goes into the report too: a tag where zan mostly declines gains
/// the users nothing.
///
/// v4.37.1 is the toolchain of a new project. For each tag, the sweep of
/// the replay (`--sweep`) gave its evidence on the commit that put it here.
const ENABLED_TAGS: &[&str] = &["v4.38.0-rc2", "v4.37.1", "v4.37.0", "v4.36.0", "v4.35.0"];

/// The directory in `.lake/zan` where `check` keeps both answers when they
/// differ.
const DIFFERENCES: &str = "setup-file-native";

/// The variables of Lake and Lean that can have any value: Lake v4.37.0
/// does not read them for the answer, or `zan_plan::LakeEnv` models them.
/// `lake serve` sets most of them for the language server, which gives
/// them to `lake setup-file`. [`check_environment`] allows some others
/// with some values, and zan declines when another one is set, because it
/// does not know if Lake reads it for the answer.
const KNOWN_VARIABLES: [&str; 11] = [
    "LAKE",
    "LAKE_ARTIFACT_CACHE",
    "LAKE_CACHE_DIR",
    "LAKE_CONFIG",
    "LAKE_NO_CACHE",
    "LEAN_AR",
    "LEAN_CC",
    "LEAN_GITHASH",
    "LEAN_PATH",
    "LEAN_RECURSION_COUNT",
    "LEAN_SRC_PATH",
];

/// The value of [`MODE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// No value: on for the tags in [`ENABLED_TAGS`].
    Default,
    /// `off`, or a value that zan does not know.
    Off,
    /// `check`.
    Check,
    /// `on`.
    On,
}

impl Mode {
    /// The mode in the environment of zan.
    pub(crate) fn get() -> Mode {
        Mode::of(std::env::var_os(MODE).as_deref())
    }

    fn of(value: Option<&OsStr>) -> Mode {
        match value.map(OsStr::as_bytes) {
            None | Some(b"") => Mode::Default,
            Some(b"on") => Mode::On,
            Some(b"check") => Mode::Check,
            Some(_) => Mode::Off,
        }
    }

    /// `true` if zan gives its own answer before the record and Lake.
    pub(crate) fn answers(self) -> bool {
        match self {
            Mode::On => true,
            Mode::Default => !ENABLED_TAGS.is_empty(),
            Mode::Off | Mode::Check => false,
        }
    }

    /// `true` if zan gives its own answer for the toolchain tag `tag`
    /// when the probe is built: with [`Mode::On`] for each tag that zan
    /// compared with its Lake, and with no mode for the tags in
    /// [`ENABLED_TAGS`]. This is the rule of [`plan_setup`].
    fn answers_for(self, tag: &str) -> bool {
        let compared = setup::is_checked(tag) && Epoch::for_tag(tag).is_some();
        match self {
            Mode::On => compared,
            Mode::Default => compared && ENABLED_TAGS.contains(&tag),
            Mode::Off | Mode::Check => false,
        }
    }
}

/// `false` if [`build_probe`] does nothing for any toolchain: in CI, with
/// `-q` or `--json`, or when `lake setup-file` gives no answer of zan in
/// this mode. This needs no toolchain.
pub(crate) fn may_build_probe(out: &crate::Output) -> bool {
    !crate::cache_get::in_ci()
        && matches!(
            out.mode(),
            zan_output::Mode::Normal | zan_output::Mode::Verbose
        )
        && Mode::get().answers()
}

/// After a get of the Mathlib cache for the project in `root`, build the
/// probe for the toolchain in `dir`, if `lake setup-file` needs it for
/// its own answer and it is not built. With no mode, `lake setup-file`
/// does not build the probe while the editor waits, so a user who only
/// gets the cache and opens the editor would else never get the answer of
/// zan. With `on`, the editor does not wait for the build.
///
/// The user already waits for the get, and the build takes seconds, once
/// for each toolchain. It needs no network. zan does not build it in CI,
/// where the editor does not run, and not with `-q` or `--json`, where it
/// cannot say what it does. A failure is a warning: the get has its files,
/// and `lake setup-file` runs Lake. Ctrl-C stops zan as during the get,
/// which wrote its files and its record before. The build writes the
/// probe in a staging directory and moves it in place under a lock (see
/// `zan_probe::Probe::program`), so two zans build it once, and a killed
/// build leaves no probe.
pub(crate) fn build_probe(root: &Path, dir: &Path, store_root: &Path, out: &crate::Output) {
    if !may_build_probe(out) {
        return;
    }
    let Ok(lean) = zan_probe::Toolchain::open(dir) else {
        return;
    };
    let Some(tag) = lean.release().map(ToString::to_string) else {
        return;
    };
    if !Mode::get().answers_for(&tag) {
        return;
    }
    let Ok(store) = zan_store::Store::open(store_root) else {
        return;
    };
    let mut prober = Prober::new(&store, root, || Ok(dir.to_path_buf()));
    let Ok((probe, lean)) = prober.project() else {
        return;
    };
    if probe.is_built(lean) {
        return;
    }
    let started = Instant::now();
    let mut built = false;
    let result = probe.program_with_progress(lean, &mut |step| match step {
        zan_probe::Step::Wait { .. } => {
            out.summary(&format!("Waiting for another zan to build its probe for {tag}"));
        }
        zan_probe::Step::Build { .. } => {
            built = true;
            out.summary(&format!(
                "Building the probe of zan for {tag}, once for this toolchain, so that the editor gets the answer of zan"
            ));
        }
        _ => {}
    });
    match result {
        Ok(_) if built => out.summary(&format!(
            "Built the probe in {}",
            zan_output::format::duration(started.elapsed())
        )),
        // On Windows the probe is new, and a failed build is no warning.
        Err(e) if built && !cfg!(windows) => out.warn(&format!(
            "zan could not build its probe: {e}. The editor gets the answer of Lake"
        )),
        // Another zan built it, or the toolchain has no probe, which gives
        // an error with no build.
        _ => {}
    }
}

/// Why zan gives no answer: a kind and the details, as `kind: details`.
pub(crate) type Decline = String;

fn decline(kind: &str, details: impl std::fmt::Display) -> Decline {
    format!("{kind}: {details}")
}

/// The time of each part of one native answer, for the debug output.
#[derive(Debug)]
pub(crate) struct Split {
    last: Instant,
    parts: Vec<(&'static str, Duration)>,
}

impl Split {
    /// A split whose first part starts now.
    pub(crate) fn new() -> Split {
        Split {
            last: Instant::now(),
            parts: Vec::new(),
        }
    }

    /// The end of the part `part`, which started at the end of the last
    /// part.
    fn mark(&mut self, part: &'static str) {
        let now = Instant::now();
        self.parts.push((part, now - self.last));
        self.last = now;
    }

    /// Each part and its time in milliseconds, as `part 1.25, part 0.50`.
    pub(crate) fn text(&self) -> String {
        let parts: Vec<String> = self
            .parts
            .iter()
            .map(|(part, took)| format!("{part} {:.2}", took.as_secs_f64() * 1000.0))
            .collect();
        parts.join(", ")
    }
}

/// An answer of zan.
#[derive(Debug)]
pub(crate) struct Answer {
    /// The bytes that Lake would write on stdout.
    pub(crate) text: String,
    /// Each file that zan read for the answer, or that Lake would read.
    pub(crate) files: Vec<PathBuf>,
}

/// The answer of zan for `request`: the bytes that Lake would write on
/// stdout, with exit code 0. `stdin` is the header on stdin, if the request
/// has one. `mode` is [`Mode::Default`] when the tag must be in
/// [`ENABLED_TAGS`].
pub(crate) fn answer(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    request: &Request,
    stdin: Option<&[u8]>,
    mode: Mode,
    split: &mut Split,
) -> Result<Answer, Decline> {
    // A file that changed after this time, or less than `RACY` before it,
    // can have changed while zan read it.
    let started = SystemTime::now();
    check_environment(given, &lake.dir, &lake.cwd)?;
    let given_header = match (&request.header, stdin) {
        (Given::Stdin, Some(bytes)) => Some(header_json(bytes)?),
        (Given::Argument(text), _) => Some(header_json(text.as_bytes())?),
        (Given::File, _) => None,
        (Given::Stdin, None) => return Err(decline("header", "no stdin")),
    };
    // Lake finds the module from the real path of the file.
    let file = fs::canonicalize(lake.cwd.join(&request.file))
        .map_err(|_| decline("file", "the file does not exist"))?;
    let file_text = file
        .to_str()
        .ok_or_else(|| decline("file", "the path is not UTF-8"))?
        .to_owned();
    let mut closure = Closure::default();
    closure.add(file.clone(), matches!(request.header, Given::File));
    split.mark("request");

    let found = zan_workspace::find_root(&lake.cwd, Some(&lake.cwd))
        .map_err(|e| decline("workspace", e))?;
    // Lake takes the real path of the current directory as the directory
    // of the workspace.
    if fs::canonicalize(&lake.cwd).ok().as_deref() != Some(found.dir.as_path()) {
        return Err(decline("workspace", "the directory is not a real path"));
    }
    split.mark("root");
    let store = zan_store::Store::open(&lake.cache).map_err(|e| decline("workspace", e))?;
    let mut prober = Prober::new(&store, &found.dir, || Ok(lake.dir.clone()));
    let (probe, lean) = prober.project().map_err(|e| decline("probe", &e.message))?;
    split.mark("probe");
    let plan_setup = plan_setup(given, lean, lake.cwd.clone(), mode)?;
    // With no mode, the editor waits for this answer, so zan does not
    // compile the probe here, as the build gate of `lake build` does not.
    if mode == Mode::Default && !probe.is_built(lean) {
        return Err(decline("probe", "not built"));
    }
    let mut reader = zan_plan::Reader::new(probe, lean);
    let ws =
        zan_workspace::Workspace::load(&found, &mut reader).map_err(|e| decline("workspace", e))?;
    check_workspace(&ws, &mut closure)?;
    closure.add(found.dir.join(&ws.config_file), true);
    let outputs = reader.outputs();
    let mut loaded =
        zan_plan::load(&ws, outputs, &plan_setup).map_err(|e| decline("workspace", e))?;
    // The probe output of each package, in the order of the packages.
    let configs: Vec<&zan_probe::ProbeOutput> = std::iter::once(".")
        .chain(ws.packages.iter().map(|p| p.rel_dir.as_str()))
        .map(|dir| {
            outputs
                .get(dir)
                .ok_or_else(|| decline("probe", format!("no output for {dir}")))
        })
        .collect::<Result<_, _>>()?;
    if configs.len() != loaded.workspace.packages.len() {
        return Err(decline("probe", "the packages are not the same"));
    }
    let mut exes = Vec::new();
    let dirs = std::iter::once(found.dir.clone())
        .chain(ws.packages.iter().map(|p| found.dir.join(&p.rel_dir)));
    for ((pkg, config), dir) in loaded.workspace.packages.iter().zip(&configs).zip(dirs) {
        if pkg.cache_write {
            return Err(decline("config", "Lake's artifact cache is on"));
        }
        exes.push(check_dirs(&pkg.name, &dir, config)?);
    }

    let w = &loaded.workspace;
    let (p, l, module) = module_by_src(&w.packages, &exes, &file_text)?;
    let (pkg, lib, config) = (&w.packages[p], &w.packages[p].libs[l], configs[p]);
    check_library(pkg, lib, config, l)?;
    let edited = Edited {
        module,
        package: pkg.id.clone(),
        options: options(lib)?,
    };
    if p > 0 {
        let build = text(config.package(), "buildDir").unwrap_or(".lake/build");
        let dir = found.dir.join(&ws.packages[p - 1].rel_dir);
        if !dir.join(build).is_dir() {
            return Err(decline(
                "package",
                "Lake would download a build of the package",
            ));
        }
    }
    split.mark("config");
    let header = if let Some(header) = given_header {
        header
    } else {
        let text = fs::read_to_string(&file).map_err(|e| decline("header", e))?;
        zan_imports::parse(&text).map_err(|e| decline("header", e))?
    };
    split.mark("header");
    finish(
        &mut loaded.workspace,
        edited,
        &header,
        closure,
        started,
        split,
    )
}

/// The edited module, with what the answer takes from its library.
struct Edited {
    module: Name,
    package: Option<String>,
    options: BTreeMap<String, setup::OptionValue>,
}

/// The setup of the plan for the toolchain `lean`. Decline for a toolchain
/// whose rules zan did not compare with its Lake, and in [`Mode::Default`]
/// for a tag that is not in [`ENABLED_TAGS`].
fn plan_setup(
    given: &BTreeMap<OsString, OsString>,
    lean: &zan_probe::Toolchain,
    cwd: PathBuf,
    mode: Mode,
) -> Result<zan_plan::Setup, Decline> {
    let Some(tag) = lean.release().map(ToString::to_string) else {
        return Err(decline("toolchain", "no release tag"));
    };
    if !setup::is_checked(&tag) || Epoch::for_tag(&tag).is_none() {
        return Err(decline(
            "toolchain",
            format!("{tag} was not compared with its Lake"),
        ));
    }
    if mode == Mode::Default && !ENABLED_TAGS.contains(&tag.as_str()) {
        return Err(decline("toolchain", format!("not on for {tag}")));
    }
    let env = zan_plan::LakeEnv::new(|key| given.get(OsStr::new(key)).cloned(), cwd)
        .ok_or_else(|| decline("environment", "LAKE_CACHE_DIR is not set"))?;
    let githash = match given
        .get(OsStr::new("LEAN_GITHASH"))
        .and_then(|v| v.to_str())
    {
        Some(v) if !v.is_empty() => v.to_owned(),
        _ => lean.githash().to_owned(),
    };
    Ok(zan_plan::Setup {
        tag,
        githash,
        platform: None,
        env,
    })
}

/// The answer for the edited module with `header`: trace its imports in
/// `w`, and give the answer if Lake would do nothing with each one and no
/// file of `closure` changed since `started`.
fn finish(
    w: &mut zan_trace::Workspace,
    edited: Edited,
    header: &Header,
    mut closure: Closure,
    started: SystemTime,
    split: &mut Split,
) -> Result<Answer, Decline> {
    let claimed = |name: &Name| owners(&w.packages, name).next().is_some();
    let targets = header
        .imports
        .iter()
        .filter(|imp| claimed(&imp.module))
        .map(|imp| Target::Module(imp.module.clone()))
        .collect();
    w.targets = Some(targets);
    let w = &*w;
    let reports = zan_trace::trace_workspace(w);
    split.mark("trace");
    let modules = modules(w, &reports, &mut closure)?;
    known_jobs(w, &reports, &mut closure)?;
    split.mark("modules");

    // The first stat of the files of the answer, after zan read them.
    let first = closure.stat(started)?;
    split.mark("stat");
    let no_source = Found::NoSource;
    let find = |name: &Name| -> Option<&Found> {
        match modules.get(name) {
            Some(found) => Some(found),
            None if owners(&w.packages, name).next().is_some() => Some(&no_source),
            None => None,
        }
    };
    let epoch = Epoch::for_tag(&w.tag)
        .ok_or_else(|| decline("toolchain", format!("{} has no epoch", w.tag)))?;
    let level = Level::of_setup(header.is_module, epoch);
    let import_arts = setup::trans_import_arts(&edited.module, header, level, false, find)
        .map_err(|d| decline("imports", format!("{d:?}")))?;
    let answer = ModuleSetup {
        name: edited.module.to_string(),
        package: edited.package,
        is_module: header.is_module,
        import_arts,
        dynlibs: Vec::new(),
        plugins: Vec::new(),
        options: edited.options,
    }
    .render()
    .map_err(|d| decline("answer", format!("{d:?}")))?;
    split.mark("render");
    // The second stat. Lake takes no lock, so this is the only protection
    // against a build that changed a file while zan read it.
    closure.unchanged(&first)?;
    split.mark("stat again");
    Ok(Answer {
        text: answer,
        files: closure.read(),
    })
}

/// Compare the answer `ours` of zan with the answer of Lake (`stdout` and
/// `status`) in the workspace `cwd`, for `check`. Tell the result with `debug`. When they differ,
/// write one line on stderr and keep both answers in
/// `.lake/zan/setup-file-native/<name>`.
pub(crate) fn compare(
    cwd: &Path,
    name: &str,
    ours: &Result<Answer, Decline>,
    took: Duration,
    stdout: &[u8],
    status: ExitStatus,
    debug: impl Fn(&str),
) {
    let ms = took.as_secs_f64() * 1000.0;
    let ours = match ours {
        Ok(ours) => ours.text.as_str(),
        Err(why) => {
            debug(&format!("native: declined: {why} (zan {ms:.1} ms)"));
            return;
        }
    };
    if status.success() && ours.as_bytes() == stdout {
        debug(&format!("native: same (zan {ms:.1} ms)"));
        return;
    }
    debug(&format!("native: differs (zan {ms:.1} ms)"));
    let dir = cwd.join(".lake/zan").join(DIFFERENCES);
    let saved = fs::create_dir_all(&dir).is_ok()
        && fs::write(dir.join(format!("{name}.zan")), ours).is_ok()
        && fs::write(dir.join(format!("{name}.lake")), stdout).is_ok()
        && fs::write(
            dir.join(format!("{name}.code")),
            format!("{:?}\n", status.code()),
        )
        .is_ok();
    let place = if saved {
        format!("both answers are in {}", dir.display())
    } else {
        "zan could not save them".to_owned()
    };
    let _ = writeln!(
        std::io::stderr().lock(),
        "zan: setup-file: the native answer is not the answer of Lake; {place}"
    );
}

/// Decline when the environment has a variable that changes the answer
/// in a way that zan does not model, or when Lake would read a user
/// configuration file. `toolchain` is the directory of the toolchain of
/// the Lake that runs, and `cwd` the directory where it runs.
fn check_environment(
    given: &BTreeMap<OsString, OsString>,
    toolchain: &Path,
    cwd: &Path,
) -> Result<(), Decline> {
    // The same file, after symbolic links. Lake finds its own toolchain
    // from these variables, and zan knows only `toolchain`.
    let same = |value: &OsStr, path: &Path| {
        fs::canonicalize(path)
            .is_ok_and(|real| fs::canonicalize(cwd.join(value)).ok() == Some(real))
    };
    for (name, value) in given {
        let bytes = name.as_bytes();
        if !(bytes.starts_with(b"LAKE") || bytes.starts_with(b"LEAN"))
            || KNOWN_VARIABLES.iter().any(|known| name == *known)
        {
            continue;
        }
        let allowed = match bytes {
            b"LAKE_HOME" | b"LEAN_SYSROOT" => same(value, toolchain),
            b"LEAN" => same(value, &toolchain.join("bin").join("lean")),
            // Lake fails on a map that is not JSON. The URLs do not
            // change the answer when the checkouts are at their revision.
            b"LAKE_PKG_URL_MAP" => value == "{}",
            b"LAKE_RESTORE_ARTIFACTS" => value.is_empty(),
            _ => false,
        };
        if !allowed {
            return Err(decline(
                "environment",
                format!("{} is set", name.to_string_lossy()),
            ));
        }
    }
    // Lake reads `LAKE_CONFIG`, else `~/.lake/config.toml`, if the file
    // exists, and stops with an error on a bad file.
    let config = match (
        given.get(OsStr::new("LAKE_CONFIG")),
        given.get(OsStr::new("HOME")),
    ) {
        (Some(path), _) => Some(PathBuf::from(path)),
        (None, Some(home)) => Some(Path::new(home).join(".lake").join("config.toml")),
        (None, None) => None,
    };
    if config.is_some_and(|path| !path.as_os_str().is_empty() && cwd.join(path).exists()) {
        return Err(decline(
            "environment",
            "a configuration file of Lake exists",
        ));
    }
    Ok(())
}

/// The header in the JSON of the request. Lake reads only the first line
/// of stdin. zan takes only the JSON that the language server writes
/// (`Json.compress` of `ModuleHeader`, with keys in order), with or without
/// a newline at the end, so that it never reads a header in another way
/// than Lake.
fn header_json(bytes: &[u8]) -> Result<Header, Decline> {
    let line = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let bad = || decline("header", "not the JSON of the language server");
    let value: Value = serde_json::from_slice(line).map_err(|_| bad())?;
    let is_module = value
        .get("isModule")
        .and_then(Value::as_bool)
        .ok_or_else(bad)?;
    let mut imports = Vec::new();
    for imp in value
        .get("imports")
        .and_then(Value::as_array)
        .ok_or_else(bad)?
    {
        let flag = |key: &str| imp.get(key).and_then(Value::as_bool).ok_or_else(bad);
        let module = imp
            .get("module")
            .and_then(Value::as_str)
            .and_then(Name::from_json_str)
            .ok_or_else(bad)?;
        imports.push(zan_trace::setup::Import {
            module,
            import_all: flag("importAll")?,
            is_exported: flag("isExported")?,
            is_meta: flag("isMeta")?,
        });
    }
    let header = Header { imports, is_module };
    if header_line(&header).as_bytes() != line {
        return Err(bad());
    }
    Ok(header)
}

/// The JSON of `header` as the language server writes it.
fn header_line(header: &Header) -> String {
    let imports: Vec<String> = header
        .imports
        .iter()
        .map(|imp| {
            format!(
                r#"{{"importAll":{},"isExported":{},"isMeta":{},"module":{}}}"#,
                imp.import_all,
                imp.is_exported,
                imp.is_meta,
                Value::String(imp.module.to_string()),
            )
        })
        .collect();
    format!(
        r#"{{"imports":[{}],"isModule":{}}}"#,
        imports.join(","),
        header.is_module
    )
}

/// Decline for a workspace that Lake would change or fail to load, and
/// add the manifest and the configuration files to `closure`.
fn check_workspace(ws: &zan_workspace::Workspace, closure: &mut Closure) -> Result<(), Decline> {
    let manifest_path = ws.dir.join(&ws.manifest_file);
    closure.add(manifest_path, true);
    closure.add(ws.dir.join(OVERRIDES_FILE), true);
    match &ws.manifest {
        None if !ws.config.requires.is_empty() || !ws.packages.is_empty() => {
            return Err(decline("manifest", "no manifest"));
        }
        Some(m)
            if m.packages_dir
                .as_deref()
                .is_some_and(|d| d != ws.packages_dir) =>
        {
            return Err(decline("manifest", "another packages directory"));
        }
        _ => {}
    }
    let nodes = std::iter::once(zan_workspace::Node::Root)
        .chain((0..ws.packages.len()).map(zan_workspace::Node::Package));
    for node in nodes {
        for edge in ws.edges(node) {
            if edge.to.is_none() {
                return Err(decline(
                    "manifest",
                    format!("{} is not in the manifest", edge.require.name),
                ));
            }
        }
    }
    for pkg in &ws.packages {
        let name = &pkg.entry.name;
        let Source::Git { rev, sub_dir, .. } = &pkg.entry.source else {
            return Err(decline("package", format!("{name} is a path dependency")));
        };
        if sub_dir.is_some() {
            return Err(decline("package", format!("{name} is in a subdirectory")));
        }
        let dir = ws.dir.join(&pkg.rel_dir);
        // Lake uses the real path of the package directory.
        if fs::canonicalize(&dir).ok().as_deref() != Some(dir.as_path()) {
            return Err(decline("package", format!("{name}: not a real path")));
        }
        let zan_workspace::PackageState::Read { file, .. } = &pkg.state else {
            return Err(decline("package", format!("{name}: no configuration")));
        };
        closure.add(dir.join(file), true);
        // Lake checks out the revision of the manifest if the checkout is
        // at another commit.
        let head = dir.join(".git/HEAD");
        let text = fs::read_to_string(&head)
            .map_err(|_| decline("package", format!("{name}: no .git/HEAD")))?;
        if text.trim_end() != rev {
            return Err(decline(
                "package",
                format!("{name}: the checkout is not at the revision of the manifest"),
            ));
        }
        closure.add(head, true);
    }
    Ok(())
}

/// `true` for a directory setting that Lake joins to the same text as
/// zan: none, `.`, or a relative path of plain parts.
fn simple_dir(value: Option<&Value>) -> bool {
    match value {
        None => true,
        Some(Value::String(s)) => {
            s == "."
                || (!s.contains('\\')
                    && s.split('/')
                        .all(|part| !part.is_empty() && part != "." && part != ".."))
        }
        Some(_) => false,
    }
}

fn text<'a>(config: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    config.get(key).and_then(Value::as_str)
}

/// Decline for directory settings that zan does not join as Lake does.
/// Give the source files of the roots of the executables of the package
/// in `dir`, for [`module_by_src`].
fn check_dirs(
    name: &Name,
    dir: &Path,
    config: &zan_probe::ProbeOutput,
) -> Result<Vec<String>, Decline> {
    let pkg = config.package();
    let bad = |key: &str| {
        decline(
            "config",
            format!("{name}: {key} is not a plain relative path"),
        )
    };
    for key in ["srcDir", "buildDir", "leanLibDir", "irDir"] {
        if !simple_dir(pkg.get(key)) {
            return Err(bad(key));
        }
    }
    for lib in config.lean_libs() {
        if !simple_dir(lib.get("srcDir")) {
            return Err(bad("srcDir of a library"));
        }
    }
    let mut roots = Vec::new();
    for exe in config.lean_exes() {
        if !simple_dir(exe.get("srcDir")) {
            return Err(bad("srcDir of an executable"));
        }
        let exe_name = exe.get("name").and_then(Value::as_str).unwrap_or_default();
        let root = exe.get("root").and_then(Value::as_str).unwrap_or(exe_name);
        let mut path = dir.to_path_buf();
        for dir in [
            text(pkg, "srcDir"),
            exe.get("srcDir").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .filter(|d| *d != ".")
        {
            path.push(dir);
        }
        let path = source_file(&path, &Name::parse(root))
            .ok_or_else(|| decline("config", format!("{name}: the root of an executable")))?;
        roots.push(path);
    }
    Ok(roots)
}

/// Decline for a library whose answer needs what zan does not model.
fn check_library(
    pkg: &zan_trace::Package,
    lib: &zan_trace::Library,
    config: &zan_probe::ProbeOutput,
    index: usize,
) -> Result<(), Decline> {
    let name = &lib.name;
    if config.is_partial() {
        return Err(decline("config", "a partial probe output"));
    }
    if let Some(why) = [
        &lib.custom_deps,
        &lib.native_libs,
        &lib.hidden,
        &lib.unknown,
    ]
    .into_iter()
    .flatten()
    .next()
    {
        return Err(decline("config", format!("{name}: {why}")));
    }
    if lib.precompile_imports || lib.should_precompile || pkg.extern_libs {
        return Err(decline("config", format!("{name}: native code")));
    }
    let lib_config = config
        .lean_libs()
        .iter()
        .filter_map(Value::as_object)
        .nth(index)
        .ok_or_else(|| decline("config", format!("{name}: not in the probe output")))?;
    for config in [config.package(), lib_config] {
        let build_type = config.get("buildType").filter(|t| **t != "release");
        if let Some(t) = build_type {
            return Err(decline("config", format!("{name}: buildType {t}")));
        }
    }
    for (key, value) in [config.package(), lib_config]
        .iter()
        .flat_map(|c| ["moreServerOptions", "moreServerArgs"].map(|k| (k, c.get(k))))
    {
        if value.is_some() {
            return Err(decline("config", format!("{name}: {key}")));
        }
    }
    Ok(())
}

/// The path of the file of `module` under `base` with the extension `ext`.
/// `None` for a name that is not plain (see `setup::ModuleSetup::render`).
fn module_file(base: &Path, module: &Name, ext: &str) -> Option<String> {
    let text = module.to_string();
    if !is_plain(&text) {
        return None;
    }
    let mut path = base.to_str()?.to_owned();
    for part in text.split('.') {
        path.push('/');
        path.push_str(part);
    }
    path.push('.');
    path.push_str(ext);
    Some(path)
}

/// The source file of the module `module` in `base`, as `modToFilePath`
/// of Lake gives it: each part with no escapes, as one more directory, and
/// `.lean` at the end. Executables use it for their root, as `check-yaml`
/// in Mathlib. `None` for the anonymous name, a number part, and a part
/// that is not one plain file name.
fn source_file(base: &Path, module: &Name) -> Option<String> {
    let mut path = base.to_str()?.to_owned();
    for part in module.parts() {
        let Part::Str(part) = part else {
            return None;
        };
        if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
            return None;
        }
        path.push('/');
        path.push_str(part);
    }
    if module.is_anonymous() {
        return None;
    }
    path.push_str(".lean");
    Some(path)
}

/// `true` for a name whose parts are ASCII identifiers, which Lean writes
/// with no escapes.
fn is_plain(name: &str) -> bool {
    name.split('.').all(|part| {
        let mut bytes = part.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'\'' | b'!' | b'?'))
    })
}

/// The packages that have `name`, each with the library that Lake takes
/// for it: the last library of the package that can build it
/// (`Package.findModule?`).
fn owners<'a>(
    packages: &'a [zan_trace::Package],
    name: &'a Name,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    packages.iter().enumerate().filter_map(move |(p, pkg)| {
        pkg.libs
            .iter()
            .rposition(|lib| lib.is_buildable(name))
            .map(|l| (p, l))
    })
}

/// The module of the file `path` (a real path), as
/// `Workspace.findModuleBySrc?` finds it: the packages in order, in each
/// package the libraries from the last one, then the executables. The
/// package and library indices and the name. `exes` has the roots of the
/// executables of each package.
fn module_by_src(
    packages: &[zan_trace::Package],
    exes: &[Vec<String>],
    path: &str,
) -> Result<(usize, usize, Name), Decline> {
    for (p, pkg) in packages.iter().enumerate() {
        for (l, lib) in pkg.libs.iter().enumerate().rev() {
            let src = lib
                .src_dir
                .to_str()
                .ok_or_else(|| decline("config", "a source directory is not UTF-8"))?;
            // `LeanLib.findModuleBySrc?`: the text after the source
            // directory, with its first character removed, then `.lean`
            // or a separator removed at the end.
            let Some(rest) = path.strip_prefix(src) else {
                continue;
            };
            let mut chars = rest.chars();
            let first = chars.next();
            let rest = chars.as_str();
            let Some(stem) = rest
                .strip_suffix(".lean")
                .or_else(|| rest.strip_suffix('/'))
            else {
                continue;
            };
            let name = Name::from_strs(stem.split('/'));
            if !lib.is_buildable(&name) {
                continue;
            }
            if first != Some('/') || !is_plain(stem.replace('/', ".").as_str()) {
                return Err(decline("module", "the path of the file is not plain"));
            }
            return Ok((p, l, name));
        }
        if exes
            .get(p)
            .is_some_and(|roots| roots.iter().any(|r| r == path))
        {
            return Err(decline("module", "the file is the root of an executable"));
        }
    }
    Err(decline(
        "module",
        "the file is not in a library of the workspace",
    ))
}

/// The header and the outputs of each module that the trace followed, by
/// name. Decline unless Lake would do nothing with each one. Add the files
/// that zan read for them to `closure`.
fn modules(
    w: &zan_trace::Workspace,
    reports: &[Report],
    closure: &mut Closure,
) -> Result<HashMap<Name, Found>, Decline> {
    // A module that zan does not know for its own reason comes first, before
    // the modules that import it: its reason is the cause. This changes only
    // the text of the reason, as such a module is never up to date.
    let cause = reports
        .iter()
        .find(|r| matches!(&r.action, Action::Unknown(why) if !matches!(why, Unknown::Import(_))));
    if let Some(report) = cause {
        return Err(decline(
            "trace",
            format!("{}: {:?}", report.module, report.action),
        ));
    }
    let mut modules = HashMap::with_capacity(reports.len());
    for report in reports {
        let name = &report.module;
        if !matches!(report.action, Action::UpToDate) {
            return Err(decline("trace", format!("{name}: {:?}", report.action)));
        }
        if !matches!(report.class, Class::SameTree | Class::SameDepHash) {
            return Err(decline("trace", format!("{name}: {:?}", report.class)));
        }
        let mut found = owners(&w.packages, name);
        let (Some((p, l)), None) = (found.next(), found.next()) else {
            return Err(decline(
                "module",
                format!("{name}: not in exactly one package"),
            ));
        };
        let (pkg, lib) = (&w.packages[p], &w.packages[p].libs[l]);
        if report.package.as_ref() != Some(&pkg.name) || report.library.as_ref() != Some(&lib.name)
        {
            return Err(decline("module", format!("{name}: another library")));
        }
        let bad = || decline("module", format!("{name}: not a plain name or path"));
        let source = module_file(&lib.src_dir, name, "lean").ok_or_else(bad)?;
        let text = fs::read_to_string(&source).map_err(|e| decline("module", e))?;
        let header = zan_imports::parse(&text).map_err(|e| decline("module", e))?;
        let lib_file = |ext: &str| module_file(&pkg.lib_dir, name, ext).ok_or_else(bad);
        let ir_file = |ext: &str| module_file(&pkg.ir_dir, name, ext).ok_or_else(bad);
        let outputs = Outputs {
            olean: lib_file("olean")?,
            module: if header.is_module {
                Some(ModuleOutputs {
                    olean_server: lib_file("olean.server")?,
                    olean_private: lib_file("olean.private")?,
                    ir_sig: lib_file("ir.sig")?,
                    ir: lib_file("ir")?,
                })
            } else {
                None
            },
        };
        // The files that the trace read: the source, the trace, and each
        // artifact that `Module.checkArtifactsExist` asks for, with its
        // `.hash` file.
        closure.add(PathBuf::from(source), true);
        closure.add(PathBuf::from(lib_file("trace")?), true);
        let mut artifacts = vec![lib_file("olean")?, lib_file("ilean")?, ir_file("c")?];
        if header.is_module {
            for ext in ["olean.server", "olean.private", "ir.sig", "ir"] {
                artifacts.push(lib_file(ext)?);
            }
        }
        for artifact in artifacts {
            closure.add(PathBuf::from(format!("{artifact}.hash")), true);
            closure.add(PathBuf::from(artifact), true);
        }
        modules.insert(name.clone(), Found::One(header, outputs));
    }
    Ok(modules)
}

/// Decline if Lake runs the job of a custom target that zan computes
/// (`widgetJsAll`, which runs npm) for a library of `reports`, as `zan
/// plan` does, and add the files that the job reads to `closure`. Lake
/// runs the job before it builds a module of the library, also when the
/// module is up to date, and npm can fail.
fn known_jobs(
    w: &zan_trace::Workspace,
    reports: &[Report],
    closure: &mut Closure,
) -> Result<(), Decline> {
    let epoch = Epoch::for_tag(&w.tag);
    let mut seen: Vec<&KnownDep> = Vec::new();
    for pkg in &w.packages {
        for lib in &pkg.libs {
            let Some(dep) = &lib.known_dep else {
                continue;
            };
            let used = reports.iter().any(|r| {
                r.package.as_ref() == Some(&pkg.name) && r.library.as_ref() == Some(&lib.name)
            });
            if !used || seen.contains(&dep) {
                continue;
            }
            seen.push(dep);
            let job = dep
                .job(epoch, pkg.cache_write)
                .map_err(|why| decline("trace", format!("{}: {why}", dep.target())))?;
            if !job.up_to_date {
                return Err(decline("trace", dep.not_planned()));
            }
            let KnownDep::WidgetJsAll(dir) = dep else {
                return Err(decline("trace", format!("{}: not known", dep.target())));
            };
            widget_files(&dir.join("widget"), closure)?;
        }
    }
    Ok(())
}

/// Add the files of the job of `widgetJsAll` to `closure`: the fixed
/// files under `widget`, and each directory and file under `widget/src`,
/// also those of other extensions. A file that is added or removed
/// changes the stat of its directory.
fn widget_files(widget: &Path, closure: &mut Closure) -> Result<(), Decline> {
    for file in [
        "rollup.config.js",
        "tsconfig.json",
        "package.json",
        "package-lock.json",
        "package-lock.json.hash",
        "package-lock.json.trace",
        "js/lake.trace",
    ] {
        closure.add(widget.join(file), true);
    }
    let mut dirs = vec![widget.join("src")];
    while let Some(dir) = dirs.pop() {
        let entries = fs::read_dir(&dir).map_err(|e| decline("trace", e))?;
        for entry in entries {
            let entry = entry.map_err(|e| decline("trace", e))?;
            if entry.file_type().map_err(|e| decline("trace", e))?.is_dir() {
                dirs.push(entry.path());
            } else {
                closure.add(entry.path(), true);
            }
        }
        closure.add(dir, true);
    }
    Ok(())
}

/// `Module.serverOptions` of a module of `lib`: the `leanOptions` of the
/// package, then those of the library. zan declines before for
/// `moreServerOptions` and for a build type other than `release`.
fn options(lib: &zan_trace::Library) -> Result<BTreeMap<String, setup::OptionValue>, Decline> {
    let mut options = BTreeMap::new();
    for (name, value) in lib.options.iter() {
        let value = match value {
            zan_trace::OptionValue::Str(s) => setup::OptionValue::String(s.clone()),
            zan_trace::OptionValue::Bool(b) => setup::OptionValue::Bool(*b),
            zan_trace::OptionValue::Nat(n) => setup::OptionValue::Nat(
                u64::try_from(*n).map_err(|_| decline("config", format!("{name}: too large")))?,
            ),
        };
        options.insert(name.to_string(), value);
    }
    Ok(options)
}

/// The files that the answer depends on.
#[derive(Debug, Default)]
struct Closure {
    /// Each file, and `true` if zan read its bytes or Lake reads them for
    /// the answer. For the other files only the stat matters: the edited
    /// file when the header is not in it.
    files: Vec<(PathBuf, bool)>,
}

impl Closure {
    fn add(&mut self, path: PathBuf, read: bool) {
        self.files.push((path, read));
    }

    /// The files that zan read, or that Lake reads for the answer.
    fn read(self) -> Vec<PathBuf> {
        self.files
            .into_iter()
            .filter_map(|(path, read)| read.then_some(path))
            .collect()
    }

    /// The stat of each file. Decline if a file that zan read changed
    /// after `started`, or less than [`RACY`](super::RACY) before it.
    fn stat(&self, started: SystemTime) -> Result<Vec<Option<Stat>>, Decline> {
        let stats = self.stats_now()?;
        for ((path, read), stat) in self.files.iter().zip(&stats) {
            if *read && stat.is_some_and(|s| s.is_racy(started)) {
                return Err(decline(
                    "changed",
                    format!("{} changed in the last seconds", path.display()),
                ));
            }
        }
        Ok(stats)
    }

    /// Decline if a stat is not the same as in `first`.
    fn unchanged(&self, first: &[Option<Stat>]) -> Result<(), Decline> {
        let stats = self.stats_now()?;
        for (((path, _), before), now) in self.files.iter().zip(first).zip(&stats) {
            if now != before {
                return Err(decline(
                    "changed",
                    format!("{} changed while zan read it", path.display()),
                ));
            }
        }
        Ok(())
    }

    /// The stat of each file now, in the order of the files. Each stat
    /// starts after the call, so the order of the stats does not matter.
    /// From [`PARALLEL_FROM`](super::PARALLEL_FROM) files on, on up to
    /// [`THREADS`](super::THREADS) threads.
    fn stats_now(&self) -> Result<Vec<Option<Stat>>, Decline> {
        let run = |part: &[(PathBuf, bool)]| -> Vec<Option<Stat>> {
            part.iter().map(|(path, _)| Stat::of(path)).collect()
        };
        let count = self.files.len();
        let threads = if count < super::PARALLEL_FROM {
            1
        } else {
            std::thread::available_parallelism().map_or(4, |n| n.get().min(super::THREADS))
        };
        if threads == 1 {
            return Ok(run(&self.files));
        }
        std::thread::scope(|scope| {
            let parts: Vec<_> = self
                .files
                .chunks(count.div_ceil(threads))
                .map(|part| scope.spawn(move || run(part)))
                .collect();
            let mut stats = Vec::with_capacity(count);
            for part in parts {
                let part = part
                    .join()
                    .map_err(|_| decline("stat", "a thread of the stats failed"))?;
                stats.extend(part);
            }
            Ok(stats)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use zan_trace::{Glob, LeanOptions, Library, Package};

    use super::*;

    #[test]
    fn the_mode_is_on_by_default_for_the_enabled_tags() {
        assert_eq!(Mode::of(None), Mode::Default);
        assert_eq!(Mode::of(Some(OsStr::new(""))), Mode::Default);
        assert_eq!(Mode::of(Some(OsStr::new("on"))), Mode::On);
        assert_eq!(Mode::of(Some(OsStr::new("check"))), Mode::Check);
        assert_eq!(Mode::of(Some(OsStr::new("yes"))), Mode::Off);
        assert!(!Mode::Check.answers());
        assert!(!Mode::Off.answers());
        assert!(Mode::On.answers());
        assert_eq!(
            ENABLED_TAGS,
            &["v4.38.0-rc2", "v4.37.1", "v4.37.0", "v4.36.0", "v4.35.0"]
        );
        assert!(Mode::Default.answers());
    }

    #[test]
    fn with_no_mode_only_the_enabled_tags_answer() {
        let dir = tempfile::tempdir().unwrap();
        let given = BTreeMap::from([(
            OsString::from("LAKE_CACHE_DIR"),
            dir.path().join("cache").into_os_string(),
        )]);
        // The tag of the plan, or why zan declines.
        let tag_of = |tag: &str, mode: Mode| {
            let lean = zan_probe::Toolchain::with_githash(dir.path(), "0".repeat(40))
                .with_release(zan_version::LeanRelease::parse(tag));
            plan_setup(&given, &lean, dir.path().to_path_buf(), mode).map(|s| s.tag)
        };
        for tag in setup::CHECKED_TAGS {
            let with_no_mode = tag_of(tag, Mode::Default);
            if ENABLED_TAGS.contains(tag) {
                assert_eq!(with_no_mode.unwrap(), *tag);
            } else {
                assert_eq!(
                    with_no_mode.unwrap_err(),
                    format!("toolchain: not on for {tag}")
                );
            }
            assert_eq!(tag_of(tag, Mode::On).unwrap(), *tag);
            assert_eq!(tag_of(tag, Mode::Check).unwrap(), *tag);
        }
        // A tag that zan did not compare with its Lake declines in each mode.
        for mode in [Mode::Default, Mode::On, Mode::Check] {
            assert_eq!(
                tag_of("v4.31.0", mode).unwrap_err(),
                "toolchain: v4.31.0 was not compared with its Lake"
            );
        }
    }

    #[test]
    fn the_probe_is_needed_only_for_the_tags_with_an_answer() {
        assert!(Mode::On.answers_for("v4.37.1"));
        // zan did not compare v4.30.0 with its Lake.
        assert!(!Mode::On.answers_for("v4.30.0"));
        assert!(!Mode::Off.answers_for("v4.37.1"));
        assert!(!Mode::Check.answers_for("v4.37.1"));
        for tag in ["v4.30.0", "v4.36.0", "v4.37.0", "v4.37.1"] {
            assert_eq!(Mode::Default.answers_for(tag), ENABLED_TAGS.contains(&tag));
        }
    }

    #[test]
    fn only_the_json_of_the_language_server_is_a_header() {
        let line = r#"{"imports":[{"importAll":false,"isExported":true,"isMeta":false,"module":"Fix.A"}],"isModule":false}"#;
        let header = header_json(line.as_bytes()).unwrap();
        assert_eq!(header.imports.len(), 1);
        assert_eq!(header.imports[0].module.to_string(), "Fix.A");
        assert!(header.imports[0].is_exported);
        assert!(!header.is_module);
        let with_newline = format!("{line}\n");
        assert_eq!(header_json(with_newline.as_bytes()).unwrap(), header);
        let empty = r#"{"imports":[],"isModule":true}"#;
        assert!(header_json(empty.as_bytes()).unwrap().is_module);
        for bad in [
            // Another order of keys, white space, two lines, an escape.
            r#"{"isModule":false,"imports":[]}"#,
            r#"{"imports": [],"isModule":false}"#,
            "{\"imports\":[],\"isModule\":false}\n\n",
            "{\"imports\":[],\"isModule\":false}\n{}",
            r#"{"imports":[{"importAll":false,"isExported":true,"isMeta":false,"module":"«Fix».A"}],"isModule":false}"#,
            r#"{"imports":[{"importAll":false,"isExported":true,"module":"Fix.A"}],"isModule":false}"#,
            r#"{"imports":[],"isModule":false,"extra":1}"#,
            "",
        ] {
            assert!(header_json(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_variables_of_lake_decline() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<OsString, OsString> {
            pairs
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .collect()
        };
        let dir = tempfile::tempdir().unwrap();
        let (toolchain, other, home) = (
            dir.path().join("lean"),
            dir.path().join("other"),
            dir.path().join("home"),
        );
        for d in [toolchain.join("bin"), other.join("bin"), home.clone()] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(toolchain.join("bin/lean"), b"").unwrap();
        let check = |pairs: &[(&str, &str)]| check_environment(&env(pairs), &toolchain, dir.path());
        let lean = toolchain.join("bin/lean");
        let (toolchain_text, lean_text) = (toolchain.to_str().unwrap(), lean.to_str().unwrap());
        // What `lake serve` gives to the language server.
        assert!(
            check(&[
                ("LAKE_CACHE_DIR", "/c"),
                ("HOME", home.to_str().unwrap()),
                ("LAKE", "/l/bin/lake"),
                ("LAKE_HOME", toolchain_text),
                ("LEAN_SYSROOT", toolchain_text),
                ("LEAN", lean_text),
                ("LAKE_CONFIG", ""),
                ("LAKE_PKG_URL_MAP", "{}"),
                ("LAKE_RESTORE_ARTIFACTS", ""),
            ])
            .is_ok()
        );
        let other_text = other.to_str().unwrap();
        for (name, value) in [
            ("LAKE_INVALID_CONFIG", "x"),
            ("LAKE_OVERRIDE_LEAN", "true"),
            ("LEAN_SYSROOT", other_text),
            ("LAKE_HOME", ""),
            ("LEAN", toolchain_text),
            ("LAKE_PKG_URL_MAP", r#"{"a":"b"}"#),
            ("LAKE_RESTORE_ARTIFACTS", "1"),
            ("LAKE_CONFIG", lean_text),
        ] {
            assert!(check(&[(name, value)]).is_err(), "{name}={value}");
        }
        // `~/.lake/config.toml`.
        fs::create_dir_all(home.join(".lake")).unwrap();
        fs::write(home.join(".lake/config.toml"), b"").unwrap();
        assert!(check(&[("HOME", home.to_str().unwrap())]).is_err());
        assert!(check(&[("HOME", home.to_str().unwrap()), ("LAKE_CONFIG", "")]).is_ok());
    }

    #[test]
    fn plain_directory_settings() {
        for good in [None, Some("."), Some("src"), Some("a/b")] {
            let value = good.map(|s| Value::String(s.to_owned()));
            assert!(simple_dir(value.as_ref()), "{good:?}");
        }
        for bad in ["./src", "src/", "a//b", "..", "/abs", "a\\b", ""] {
            assert!(!simple_dir(Some(&Value::String(bad.to_owned()))), "{bad}");
        }
        assert!(!simple_dir(Some(&Value::Bool(true))));
    }

    fn library(name: &str, src: &str, globs: Vec<Glob>) -> Library {
        Library {
            name: Name::parse(name),
            src_dir: PathBuf::from(src),
            roots: vec![Name::parse(name)],
            globs,
            options: LeanOptions::new(),
            lean_args: Vec::new(),
            platform_independent: None,
            precompile_imports: false,
            should_precompile: false,
            native_libs: None,
            custom_deps: None,
            known_dep: None,
            needs: Vec::new(),
            unknown: None,
            checkout: None,
            hidden: None,
            requires_module_system: false,
            allow_non_modules: false,
            native: zan_trace::Native::of_name(name),
        }
    }

    fn package(name: &str, libs: Vec<Library>) -> Package {
        Package {
            name: Name::parse(name),
            id: Some(name.to_owned()),
            dir: PathBuf::from(format!("/w/{name}")),
            lib_dir: PathBuf::from(format!("/w/{name}/.lake/build/lib/lean")),
            ir_dir: PathBuf::from(format!("/w/{name}/.lake/build/ir")),
            native_dir: PathBuf::from(format!("/w/{name}/.lake/build/lib")),
            bin_dir: PathBuf::from(format!("/w/{name}/.lake/build/bin")),
            cache_read: true,
            cache_write: false,
            copies: zan_trace::Copies::Needed,
            libs,
            exes: Vec::new(),
            extern_libs: false,
        }
    }

    #[test]
    fn modules_are_found_by_their_source_as_lake_finds_them() {
        let all = |n: &str| vec![Glob::AndSubmodules(Name::parse(n))];
        let packages = vec![
            package(
                "root",
                vec![
                    library("Fix", "/w/root", all("Fix")),
                    library("Other", "/w/root/src", all("Other")),
                ],
            ),
            package("dep", vec![library("Dep", "/w/dep", all("Dep"))]),
        ];
        let exes = vec![vec!["/w/root/Main.lean".to_owned()], Vec::new()];
        let found = |path: &str| module_by_src(&packages, &exes, path);
        let (p, l, name) = found("/w/root/Fix/Edit.lean").unwrap();
        assert_eq!((p, l, name.to_string().as_str()), (0, 0, "Fix.Edit"));
        let (p, l, name) = found("/w/root/src/Other/A.lean").unwrap();
        assert_eq!((p, l, name.to_string().as_str()), (0, 1, "Other.A"));
        let (p, _, name) = found("/w/dep/Dep.lean").unwrap();
        assert_eq!((p, name.to_string().as_str()), (1, "Dep"));
        // Not in a library, an executable root, another extension, a
        // directory with the same start.
        for path in [
            "/w/root/Scratch.lean",
            "/w/root/Main.lean",
            "/w/root/Fix/Edit.olean",
            "/w/rootX/Fix/Edit.lean",
            "/elsewhere/Fix.lean",
        ] {
            assert!(found(path).is_err(), "{path}");
        }
    }

    #[test]
    fn the_last_library_of_a_package_owns_a_module() {
        let all = |n: &str| vec![Glob::AndSubmodules(Name::parse(n))];
        let packages = vec![
            package(
                "a",
                vec![
                    library("A", "/w/a", all("A")),
                    library("B", "/w/a/b", all("A")),
                ],
            ),
            package("c", vec![library("C", "/w/c", all("C"))]),
        ];
        let name = Name::parse("A.X");
        assert_eq!(owners(&packages, &name).collect::<Vec<_>>(), [(0, 1)]);
        assert_eq!(owners(&packages, &Name::parse("Init")).count(), 0);
    }

    #[test]
    fn module_files_are_joined_as_lake_joins_them() {
        let base = Path::new("/w/.lake/build/lib/lean");
        assert_eq!(
            module_file(base, &Name::parse("Fix.A"), "olean").as_deref(),
            Some("/w/.lake/build/lib/lean/Fix/A.olean")
        );
        assert_eq!(module_file(base, &Name::parse("«a b».C"), "olean"), None);
        let scripts = Path::new("/w/scripts");
        assert_eq!(
            source_file(scripts, &Name::parse("«check-yaml»")).as_deref(),
            Some("/w/scripts/check-yaml.lean")
        );
        assert_eq!(
            source_file(scripts, &Name::parse("Cache.Main")).as_deref(),
            Some("/w/scripts/Cache/Main.lean")
        );
        for bad in ["[anonymous]", "«..»", "«a/b»"] {
            assert_eq!(source_file(scripts, &Name::parse(bad)), None, "{bad}");
        }
        let number = Name::from_parts(vec![Part::Str("A".into()), Part::Num("1".into())]);
        assert_eq!(source_file(scripts, &number), None);
    }

    /// The second stat sees a change of a file of the answer after the
    /// first stat: Lake takes no lock, and this is the only protection.
    #[test]
    fn a_change_between_the_two_stats_declines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("A.olean");
        fs::write(&file, b"one").unwrap();
        let old = SystemTime::now() - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let mut closure = Closure::default();
        closure.add(file.clone(), false);
        let first = closure.stat(SystemTime::now()).unwrap();
        assert!(closure.unchanged(&first).is_ok());
        fs::write(&file, b"two!").unwrap();
        let why = closure.unchanged(&first).unwrap_err();
        assert!(why.starts_with("changed: "), "{why}");
    }

    #[test]
    fn the_files_of_the_record_are_those_that_zan_read() {
        let mut closure = Closure::default();
        closure.add(PathBuf::from("/p/Main.lean"), false);
        closure.add(PathBuf::from("/p/A.lean"), true);
        closure.add(PathBuf::from("/p/A.trace"), true);
        // The header of `Main.lean` came on stdin, so an edit of the file
        // keeps the record.
        let files = [PathBuf::from("/p/A.lean"), PathBuf::from("/p/A.trace")];
        assert_eq!(closure.read(), files);
    }

    #[test]
    fn a_recent_file_declines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("A.lean");
        fs::write(&file, b"import B\n").unwrap();
        let mut closure = Closure::default();
        // The start of the request is the mtime of the file, and not `now`,
        // because on a busy machine more than `RACY` can pass since the write.
        let started = fs::metadata(&file).unwrap().modified().unwrap();
        closure.add(file, true);
        assert!(closure.stat(started).is_err());
        // A file that only must exist is not checked for its times.
        let mut closure = Closure::default();
        closure.add(dir.path().join("A.lean"), false);
        assert!(closure.stat(SystemTime::now()).is_ok());
    }

    /// Each file and directory under `widget/src` enters the closure, so a
    /// new or edited widget source declines.
    #[test]
    fn widget_sources_enter_the_closure() {
        let dir = tempfile::tempdir().unwrap();
        let widget = dir.path().join("widget");
        fs::create_dir_all(widget.join("src/sub")).unwrap();
        fs::write(widget.join("src/a.ts"), "a").unwrap();
        fs::write(widget.join("src/sub/b.tsx"), "b").unwrap();
        let mut closure = Closure::default();
        widget_files(&widget, &mut closure).unwrap();
        let files: Vec<&Path> = closure.files.iter().map(|(f, _)| f.as_path()).collect();
        for file in [
            "src",
            "src/sub",
            "src/a.ts",
            "src/sub/b.tsx",
            "package-lock.json",
            "js/lake.trace",
        ] {
            assert!(files.contains(&widget.join(file).as_path()), "{file}");
        }
        assert!(closure.files.iter().all(|(_, read)| *read));
        let started = fs::metadata(widget.join("src/sub/b.tsx"))
            .unwrap()
            .modified()
            .unwrap();
        assert!(closure.stat(started).is_err());
        let mut closure = Closure::default();
        assert!(widget_files(&dir.path().join("none"), &mut closure).is_err());
    }

    #[test]
    fn stats_on_threads_keep_the_order_of_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut closure = Closure::default();
        let count = super::super::PARALLEL_FROM + 44;
        for n in 0..count {
            let path = dir.path().join(format!("{n}.olean"));
            fs::write(&path, vec![b'x'; n]).unwrap();
            closure.add(path, false);
        }
        closure.add(dir.path().join("none.olean"), false);
        let first = closure.stat(SystemTime::now()).unwrap();
        let one_by_one: Vec<Option<Stat>> = closure
            .files
            .iter()
            .map(|(path, _)| Stat::of(path))
            .collect();
        assert_eq!(first, one_by_one);
        assert_eq!(first[7].map(|stat| stat.size), Some(7));
        assert_eq!(first[count], None);
        assert!(closure.unchanged(&first).is_ok());
        // An edit in place of a file in the last part.
        fs::write(&closure.files[count - 1].0, "edit").unwrap();
        let declined = closure.unchanged(&first).unwrap_err();
        assert!(declined.starts_with("changed: "), "{declined}");
        assert!(
            declined.contains(&format!("{}.olean", count - 1)),
            "{declined}"
        );
        // A file that zan read and that changed at the start of the
        // request. The time is the mtime of the file and not `now`, because
        // on a busy machine more than `RACY` can pass since the write.
        closure.files[count - 2].1 = true;
        let started = fs::metadata(&closure.files[count - 2].0)
            .unwrap()
            .modified()
            .unwrap();
        let declined = closure.stat(started).unwrap_err();
        assert!(declined.contains("in the last seconds"), "{declined}");
    }

    #[test]
    fn options_keep_the_value_of_the_library() {
        let mut lib = library("Fix", "/w", Vec::new());
        let mut pkg = LeanOptions::new();
        pkg.insert(
            Name::parse("pp.unicode.fun"),
            zan_trace::OptionValue::Bool(true),
        );
        pkg.insert(Name::parse("maxRecDepth"), zan_trace::OptionValue::Nat(1));
        let mut own = LeanOptions::new();
        own.insert(Name::parse("maxRecDepth"), zan_trace::OptionValue::Nat(700));
        lib.options = pkg.append(&own);
        let options = options(&lib).unwrap();
        assert_eq!(options["maxRecDepth"], setup::OptionValue::Nat(700));
        assert_eq!(options["pp.unicode.fun"], setup::OptionValue::Bool(true));
        lib.options
            .insert(Name::parse("big"), zan_trace::OptionValue::Nat(u128::MAX));
        assert!(super::options(&lib).is_err());
    }
}
