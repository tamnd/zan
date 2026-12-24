//! `zan-dev replay-setup-file`: compare the `setup-file` memo of the `lake`
//! proxy with Lake (spec 18.3, level 2).
//!
//! The command sends many editor requests to the proxy, as the language
//! server does: `lake setup-file <file> -` with the header of the file as
//! JSON on stdin, sometimes with `--no-build --no-cache`. It asks Lake for
//! the answer one time for each request in each state of the project, and
//! checks that the proxy gives the same exit code and the same stdout,
//! byte for byte.
//!
//! Between the requests it changes the project at random: it touches a
//! file with no change of its bytes, edits the body or the imports of a
//! file, removes a file, edits the lakefile with no change of its options,
//! changes an option in the lakefile, changes the manifest, builds a module
//! again with Lake so that its `.olean` is new, and changes the toolchain if
//! `--toolchain` names a second one. Each change is undone by the next
//! change of the same kind. A memo that gives an old answer after one of
//! these changes gives a difference. The seed of the random order is
//! printed, so that a run can be done again.
//!
//! With `--check-changes`, the replay fails if it made fewer than one change
//! for each 10 requests, or if a kind of change that is possible in the
//! project did not happen.
//!
//! With `--edit-during N`, about one request in N also changes the project
//! while the proxy runs: an import or a body edit of a source, 100 to 1000
//! ms after the start. The edit happens only if the proxy still runs then,
//! so only when the proxy started Lake. The replay does not compare this
//! answer, because the project changed in the middle of it, but it compares
//! the next answers as usual. A memo that records the answer of such a run
//! with the new stat of the edited file gives an old answer later.
//!
//! The proxy runs with `ZAN_DEBUG_SETUP_FILE` set, so it tells on stderr if
//! it answered from its record, and if not, if it recorded the answer of
//! Lake or why not. The replay counts these lines. A proxy that does not
//! write them is counted from its resident set and processor time.
//!
//! With `--native MODE`, the proxy runs with `ZAN_SETUP_FILE_NATIVE=MODE`.
//! In `check` mode the proxy computes its own answer, runs Lake, and tells
//! on stderr if the two are the same. In `on` mode it gives its own answer
//! when it has one. The replay counts these lines and fails if one says
//! that the answers differ.
//!
//! With `--settle N`, about one request in N first waits until 2.1 s have
//! passed since the last write to the project: a change, or a run of Lake
//! or of the proxy. The native path declines for a file that changed in the
//! last 2 s, so these requests get a native answer more often. The replay
//! counts the native results of the requests that waited apart from the
//! others, and counts the same answers for each Lean tag.
//!
//! With `--out`, the report has a record of each request (`records`): the
//! step, the file, the Lean tag, the count of changes before it, the state
//! and the content of the project, and the native result. The content is a
//! hash of the edits, the lakefile, the manifest and `lean-toolchain`. The
//! state is a hash of the content and of the count of touches and builds.
//! Two runs of one zan-dev on one project give the same hashes for the same
//! files. From the records, the replay counts, for the native answers that
//! were the same as Lake's, the distinct files, the distinct (state, file)
//! pairs, the edited pairs, and the pairs only after a touch or a rebuild.
//! An edited pair is a distinct (content, file) pair with a content other
//! than the first one, so a touch or a rebuild does not make one.
//!
//! With `--sweep ROUNDS`, the command does not make random changes, but
//! rounds of few requests over many files (see [`sweep`]).
//!
//! The command writes to the files of the project and puts them back at the
//! end. Run it on a copy of the project.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::fs;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::measure::{self, Run, Samples};

mod sweep;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The options of the editor when it must not build (`dependencyBuildMode`
/// is `never`).
const NO_BUILD: [&str; 2] = ["--no-build", "--no-cache"];

/// The module prefixes of the toolchain.
const CORE: [&str; 4] = ["Init", "Std", "Lean", "Lake"];

/// A call with a larger peak resident set than this started Lake. Lake
/// loads the Lean runtime and uses more than 80 MB. The proxy uses less
/// than 20 MB when it answers from its record, also for `import Mathlib`.
///
/// Linux gives a child the peak resident set of zan-dev itself: `execve`
/// keeps the peak of the old address space, and a child of `posix_spawn`
/// or `fork` starts with the address space of zan-dev. So this test is only
/// true while zan-dev uses less than this value, see [`ran_lake`]. A replay
/// of a Mathlib project that kept all the answers of Lake went above it
/// near request 1450, and from then on each answer from the record counted
/// as a run of Lake.
const LAKE_RSS: u64 = 64 << 20;

/// Where zan-dev cannot get the peak resident set: a call that used more
/// processor time than this started Lake. On a busy machine, an answer from
/// the record for a large project can also use more.
const LAKE_CPU: Duration = Duration::from_millis(20);

/// The variable that makes the proxy tell what it did with each request.
const DEBUG: &str = "ZAN_DEBUG_SETUP_FILE";

/// The start of the lines of the proxy for [`DEBUG`].
const DEBUG_LINE: &str = "zan: setup-file: ";

/// The line of [`DEBUG`] for an answer from the record.
const FROM_RECORD: &str = "from the record";

/// The variable that selects the native answer of the proxy.
const NATIVE: &str = "ZAN_SETUP_FILE_NATIVE";

/// The start of the lines of [`DEBUG`] about the native answer.
const NATIVE_LINE: &str = "native: ";

/// The line of [`DEBUG`] for a native answer, with no run of Lake.
const NATIVE_ANSWERED: &str = "native: answered";

/// The line of [`DEBUG`] in `check` mode when the native answer is not the
/// answer of Lake.
const NATIVE_DIFFERS: &str = "differs";

/// The endings that a body edit puts at the end of a file.
const BODIES: [&str; 3] = [
    "",
    "\n-- zan-dev replay-setup-file: edit 1\n",
    "\n-- zan-dev replay-setup-file: edit 2\n",
];

/// Lean options that a lakefile edit can add, in the order of preference.
const LEAN_OPTIONS: [&str; 3] = [
    "maxHeartbeats = 400000",
    "maxRecDepth = 1024",
    "synthInstance.maxHeartbeats = 40000",
];

const USAGE: &str = "usage: zan-dev replay-setup-file --project DIR --lake PROXY [--requests N] [--seed N] [--edit-every N] [--edit-during N] [--check-changes] [--toolchain NAME] [--native off|check|on] [--settle N] [--sweep ROUNDS] [--bound N] [--file FILE]... [--out FILE]";

/// The comment that a lakefile edit with no change of the options adds.
const LAKEFILE_COMMENT_TOML: &str = "\n# zan-dev replay-setup-file: lakefile edit\n";
const LAKEFILE_COMMENT_LEAN: &str = "\n-- zan-dev replay-setup-file: lakefile edit\n";

/// With `--check-changes`, at least one change for each this many requests.
const REQUESTS_PER_CHANGE: usize = 10;

/// With `--settle`, the wait after the last write to the project: more than
/// the 2 s in which the native path takes a file as possibly changing.
const SETTLE: Duration = Duration::from_millis(2100);

/// The line of [`DEBUG`] in `check` mode when the native answer is the
/// answer of Lake, after [`NATIVE_LINE`].
const NATIVE_SAME: &str = "same";

/// The kind of edit in a record of the random changes.
const REPLAY: &str = "replay";

#[derive(Debug)]
struct Options {
    project: PathBuf,
    lake: PathBuf,
    requests: usize,
    seed: u64,
    edit_every: usize,
    /// About one request in this many has an edit while the proxy runs.
    /// 0 for none.
    edit_during: usize,
    /// Fail if there were too few changes, or a possible kind is missing.
    check_changes: bool,
    toolchain: Option<String>,
    /// The value of [`NATIVE`] for the proxy.
    native: Option<String>,
    /// About one request in this many waits until [`SETTLE`] has passed
    /// since the last write to the project. 0 for none.
    settle: usize,
    /// The rounds of [`sweep`], or 0 for the random changes.
    sweep: usize,
    /// The most modules that may import the file of an edit that is
    /// followed by requests that build.
    bound: usize,
    files: Vec<PathBuf>,
    out: Option<PathBuf>,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut project = None;
    let mut lake = None;
    let mut options = Options {
        project: PathBuf::new(),
        lake: PathBuf::new(),
        requests: 10_000,
        seed: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos().try_into().unwrap_or(u64::MAX)),
        edit_every: 25,
        edit_during: 0,
        check_changes: false,
        toolchain: None,
        native: None,
        settle: 0,
        sweep: 0,
        bound: sweep::BOUND,
        files: Vec::new(),
        out: None,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("`{arg}` needs a value"));
        match arg.as_str() {
            "--project" => project = Some(PathBuf::from(value()?)),
            "--lake" => lake = Some(PathBuf::from(value()?)),
            "--requests" => options.requests = value()?.parse()?,
            "--seed" => options.seed = value()?.parse()?,
            "--edit-every" => options.edit_every = value()?.parse::<usize>()?.max(1),
            "--edit-during" => options.edit_during = value()?.parse()?,
            "--check-changes" => options.check_changes = true,
            "--settle" => options.settle = value()?.parse()?,
            "--sweep" => options.sweep = value()?.parse()?,
            "--bound" => options.bound = value()?.parse()?,
            "--toolchain" => options.toolchain = Some(value()?.clone()),
            "--native" => {
                let mode = value()?;
                if !["off", "check", "on"].contains(&mode.as_str()) {
                    return Err(format!("`--native` needs off, check or on\n{USAGE}").into());
                }
                options.native = Some(mode.clone());
            }
            "--file" => options.files.push(PathBuf::from(value()?)),
            "--out" => options.out = Some(PathBuf::from(value()?)),
            other => return Err(format!("unknown option `{other}`\n{USAGE}").into()),
        }
    }
    options.project = fs::canonicalize(project.ok_or(USAGE)?)?;
    let lake = lake.ok_or(USAGE)?;
    options.lake = std::path::absolute(&lake)?;
    Ok(options)
}

/// A request of the editor.
#[derive(Debug, Clone)]
struct Request {
    /// The file, relative to the project.
    file: PathBuf,
    /// `true` for `--no-build --no-cache`.
    no_build: bool,
}

/// A change to the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    /// A new mtime of a source, with the same bytes.
    Touch,
    /// An edit of the body of a source, which other sources can import.
    Body,
    /// A new import in a source, or the removal of the import that the
    /// replay added.
    Import,
    /// The removal of a source, or its return.
    Remove,
    /// A comment in the lakefile, so that its options do not change.
    Lakefile,
    /// A Lean option in `lakefile.toml`.
    Options,
    /// A change of `lake-manifest.json`.
    Manifest,
    /// The other toolchain in `lean-toolchain`, or the first one again.
    Toolchain,
    /// `lake build` of a module after zan-dev removed its trace, so that
    /// Lake writes its `.olean` again.
    Rebuild,
}

impl Event {
    const ALL: [Event; 9] = [
        Event::Touch,
        Event::Body,
        Event::Import,
        Event::Remove,
        Event::Lakefile,
        Event::Options,
        Event::Manifest,
        Event::Toolchain,
        Event::Rebuild,
    ];

    fn name(self) -> &'static str {
        match self {
            Event::Touch => "touch",
            Event::Body => "body",
            Event::Import => "import",
            Event::Remove => "remove",
            Event::Lakefile => "lakefile",
            Event::Options => "options",
            Event::Manifest => "manifest",
            Event::Toolchain => "toolchain",
            Event::Rebuild => "rebuild",
        }
    }
}

/// A source file of the project, as the replay changed it.
#[derive(Debug)]
struct Source {
    original: String,
    /// The module that an import edit added, if any.
    import: Option<String>,
    /// The index in [`BODIES`].
    body: usize,
}

impl Source {
    fn text(&self) -> String {
        let mut text = self.original.clone();
        if let Some(module) = &self.import {
            let at = insert_point(&text, parse_header(&text).end);
            let line = format!("import {module}\n");
            if at == text.len() && !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            let at = at.min(text.len());
            text.insert_str(at, &line);
        }
        text.push_str(BODIES[self.body]);
        text
    }
}

/// The project and the changes that the replay made to it. On drop, it
/// writes the original files back.
#[derive(Debug)]
struct Project {
    root: PathBuf,
    /// The source files that the replay can change, by module name.
    sources: BTreeMap<String, Source>,
    /// The file of each module of the project.
    files: BTreeMap<String, PathBuf>,
    /// The imports of each module of the project, as they are now.
    imports: BTreeMap<String, Vec<String>>,
    /// Module files (`module` in the header).
    modules: BTreeSet<String>,
    /// Other files that the replay changed, with their original contents.
    others: BTreeMap<PathBuf, Vec<u8>>,
    lakefile: PathBuf,
    /// The lakefile has the comment of [`Event::Lakefile`].
    lakefile_comment: bool,
    /// The lakefile has the option of [`Event::Options`].
    lakefile_option: bool,
    /// The source that [`Event::Remove`] removed.
    removed: Option<String>,
    /// The number of touches and builds: they change the files, but not
    /// their bytes.
    generation: u64,
    toolchain: String,
    alternative: Option<String>,
}

impl Drop for Project {
    fn drop(&mut self) {
        for (module, source) in &self.sources {
            if source.import.is_some() || source.body != 0 || self.removed.as_ref() == Some(module)
            {
                let _ = fs::write(self.root.join(&self.files[module]), &source.original);
            }
        }
        for (path, bytes) in &self.others {
            let _ = fs::write(path, bytes);
        }
    }
}

impl Project {
    fn open(root: &Path, chosen: &[PathBuf], alternative: Option<String>) -> Result<Project> {
        let lakefile = ["lakefile.toml", "lakefile.lean"]
            .iter()
            .map(|name| root.join(name))
            .find(|path| path.is_file())
            .ok_or_else(|| format!("{} has no lakefile", root.display()))?;
        let toolchain = fs::read_to_string(root.join("lean-toolchain"))
            .map_err(|e| format!("cannot read the lean-toolchain file: {e}"))?;
        let mut all = Vec::new();
        lean_files(root, Path::new(""), &mut all)?;
        let mut files = BTreeMap::new();
        let mut imports = BTreeMap::new();
        let mut modules = BTreeSet::new();
        let mut texts = BTreeMap::new();
        for file in all {
            let text = fs::read_to_string(root.join(&file))?;
            let name = module_name(&file);
            let header = parse_header(&text);
            if header.is_module {
                modules.insert(name.clone());
            }
            imports.insert(name.clone(), header.modules());
            files.insert(name.clone(), file);
            texts.insert(name, text);
        }
        let chosen: Vec<String> = if chosen.is_empty() {
            files.keys().cloned().collect()
        } else {
            chosen.iter().map(|file| module_name(file)).collect()
        };
        let mut sources = BTreeMap::new();
        for name in chosen {
            let original = texts
                .remove(&name)
                .ok_or_else(|| format!("no source file for the module {name}"))?;
            let source = Source {
                original,
                import: None,
                body: 0,
            };
            sources.insert(name, source);
        }
        if sources.is_empty() {
            return Err(format!("{} has no Lean file", root.display()).into());
        }
        Ok(Project {
            root: root.to_path_buf(),
            sources,
            files,
            imports,
            modules,
            others: BTreeMap::new(),
            lakefile,
            lakefile_comment: false,
            lakefile_option: false,
            removed: None,
            generation: 0,
            toolchain,
            alternative,
        })
    }

    /// The requests: each chosen file, with and without `--no-build`.
    fn requests(&self) -> Vec<Request> {
        self.sources
            .keys()
            .flat_map(|name| {
                [false, true].map(|no_build| Request {
                    file: self.files[name].clone(),
                    no_build,
                })
            })
            .collect()
    }

    /// The text of `lean-toolchain` now, such as `leanprover/lean4:v4.37.0`.
    fn toolchain_now(&self) -> Result<String> {
        Ok(fs::read_to_string(self.root.join("lean-toolchain"))?
            .trim()
            .to_owned())
    }

    /// `true` if the project uses the toolchain of `--toolchain` now.
    fn on_alternative(&self) -> Result<bool> {
        Ok(fs::read_to_string(self.root.join("lean-toolchain"))? != self.toolchain)
    }

    /// `true` if `module` and all that it imports are in the project or in
    /// the toolchain. Lake does not build a dependency for such a file.
    fn is_light(&self, module: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut todo = vec![module.to_owned()];
        while let Some(name) = todo.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            match self.imports.get(&name) {
                Some(imports) => todo.extend(imports.iter().cloned()),
                None if is_core(&name) => {}
                None => return false,
            }
        }
        true
    }

    /// `true` if `from` imports `to`, also through other modules.
    fn reaches(&self, from: &str, to: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut todo = vec![from.to_owned()];
        while let Some(name) = todo.pop() {
            if name == to {
                return true;
            }
            if seen.insert(name.clone())
                && let Some(imports) = self.imports.get(&name)
            {
                todo.extend(imports.iter().cloned());
            }
        }
        false
    }

    /// The kinds of change that are possible in this project.
    fn possible(&self) -> Vec<Event> {
        Event::ALL
            .into_iter()
            .filter(|event| match event {
                Event::Toolchain => self.alternative.is_some(),
                Event::Options => self.lakefile.extension().is_some_and(|e| e == "toml"),
                _ => true,
            })
            .collect()
    }

    /// The text of the source of `file` as the editor has it: from the
    /// disk, or from the replay if it removed the file.
    fn text_of(&self, file: &Path) -> Result<String> {
        let module = module_name(file);
        if self.removed.as_ref() == Some(&module) {
            return Ok(self.sources[&module].text());
        }
        Ok(fs::read_to_string(self.root.join(file))?)
    }

    /// A hash of all the files that the replay changes, as they are now:
    /// [`Project::content`] and the count of touches and builds.
    fn state(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.content().hash(&mut hasher);
        self.generation.hash(&mut hasher);
        hasher.finish()
    }

    /// A hash of the contents of the files that the replay changes: the
    /// sources with their imports and bodies, the removed source, the
    /// lakefile with its options, the manifest and `lean-toolchain`. A touch
    /// or a rebuild does not change it.
    fn content(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for source in self.sources.values() {
            source.import.hash(&mut hasher);
            source.body.hash(&mut hasher);
        }
        self.removed.hash(&mut hasher);
        for path in [
            self.lakefile.clone(),
            self.root.join("lake-manifest.json"),
            self.root.join("lean-toolchain"),
        ] {
            fs::read(&path).unwrap_or_default().hash(&mut hasher);
        }
        hasher.finish()
    }

    fn write_source(&mut self, module: &str) -> Result<()> {
        let text = self.sources[module].text();
        self.imports
            .insert(module.to_owned(), parse_header(&text).modules());
        fs::write(self.root.join(&self.files[module]), text)?;
        Ok(())
    }

    /// Write `bytes` to `path`, and keep the original contents of `path`.
    fn write_other(&mut self, path: &Path, bytes: &[u8]) -> Result<()> {
        if !self.others.contains_key(path) {
            let original = fs::read(path).unwrap_or_default();
            self.others.insert(path.to_path_buf(), original);
        }
        fs::write(path, bytes)?;
        Ok(())
    }

    /// The original contents of `path` and the contents now.
    fn other(&self, path: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
        let now = fs::read(path)?;
        let original = self
            .others
            .get(path)
            .cloned()
            .unwrap_or_else(|| now.clone());
        Ok((original, now))
    }

    /// Make the change `event`. Return a description, or `None` if the
    /// change is not possible now.
    fn change(&mut self, event: Event, rng: &mut Rng) -> Result<Option<String>> {
        // A removed source comes back only with the next removal.
        let names: Vec<String> = self
            .sources
            .keys()
            .filter(|name| self.removed.as_ref() != Some(*name))
            .cloned()
            .collect();
        let Some(module) = names.get(rng.below(names.len())).cloned() else {
            return Ok(None);
        };
        let path = self.root.join(&self.files[&module]);
        Ok(Some(match event {
            Event::Touch => {
                fs::File::options()
                    .write(true)
                    .open(&path)?
                    .set_modified(SystemTime::now())?;
                self.generation += 1;
                format!("touch {}", self.files[&module].display())
            }
            Event::Remove => {
                if let Some(removed) = self.removed.take() {
                    self.write_source(&removed)?;
                    format!("restore {}", self.files[&removed].display())
                } else {
                    fs::remove_file(&path)?;
                    self.removed = Some(module.clone());
                    format!("remove {}", self.files[&module].display())
                }
            }
            Event::Rebuild => return Ok(None),
            Event::Body => {
                let source = self.sources.get_mut(&module).ok_or("no source")?;
                source.body = (source.body + 1 + rng.below(BODIES.len() - 1)) % BODIES.len();
                let body = source.body;
                self.write_source(&module)?;
                format!("body {} {body}", self.files[&module].display())
            }
            Event::Import => {
                let text = if let Some(old) = self.sources[&module].import.clone() {
                    self.sources.get_mut(&module).ok_or("no source")?.import = None;
                    format!("unimport {old} in {}", self.files[&module].display())
                } else {
                    let candidates: Vec<String> = self
                        .sources
                        .keys()
                        .filter(|other| **other != module && !self.reaches(other, &module))
                        .filter(|other| {
                            !self.modules.contains(&module) || self.modules.contains(*other)
                        })
                        .filter(|other| !self.imports[&module].contains(other))
                        .cloned()
                        .collect();
                    let Some(other) = candidates.get(rng.below(candidates.len().max(1))) else {
                        return Ok(None);
                    };
                    let other = other.clone();
                    let text = format!("import {other} in {}", self.files[&module].display());
                    self.sources.get_mut(&module).ok_or("no source")?.import = Some(other);
                    text
                };
                self.write_source(&module)?;
                text
            }
            Event::Lakefile | Event::Options => {
                let Some(text) = self.change_lakefile(event)? else {
                    return Ok(None);
                };
                text
            }
            Event::Manifest => {
                let manifest = self.root.join("lake-manifest.json");
                let (original, now) = self.other(&manifest)?;
                let next = if now == original {
                    let mut bytes = original;
                    bytes.extend_from_slice(b"\n");
                    bytes
                } else {
                    original
                };
                self.write_other(&manifest, &next)?;
                "manifest".to_owned()
            }
            Event::Toolchain => {
                let Some(alternative) = self.alternative.clone() else {
                    return Ok(None);
                };
                let file = self.root.join("lean-toolchain");
                let next = if self.on_alternative()? {
                    self.toolchain.clone()
                } else {
                    if !self.sources.keys().any(|name| self.is_light(name)) {
                        return Ok(None);
                    }
                    format!("{alternative}\n")
                };
                self.write_other(&file, next.as_bytes())?;
                format!("toolchain {}", next.trim())
            }
        }))
    }
}

impl Project {
    /// Add or remove the comment ([`Event::Lakefile`]) or the option
    /// ([`Event::Options`]) of the lakefile. `None` for an option in a
    /// `lakefile.lean`.
    fn change_lakefile(&mut self, event: Event) -> Result<Option<String>> {
        let is_toml = self.lakefile.extension().is_some_and(|e| e == "toml");
        if event == Event::Options && !is_toml {
            return Ok(None);
        }
        let lakefile = self.lakefile.clone();
        let (original, _) = self.other(&lakefile)?;
        let on = if event == Event::Options {
            self.lakefile_option = !self.lakefile_option;
            self.lakefile_option
        } else {
            self.lakefile_comment = !self.lakefile_comment;
            self.lakefile_comment
        };
        let mut next = if self.lakefile_option {
            edit_lakefile(&lakefile, &original)
        } else {
            original
        };
        if self.lakefile_comment {
            let comment = if is_toml {
                LAKEFILE_COMMENT_TOML
            } else {
                LAKEFILE_COMMENT_LEAN
            };
            next.extend_from_slice(comment.as_bytes());
        }
        self.write_other(&lakefile, &next)?;
        Ok(Some(format!("{} {}", event.name(), u8::from(on))))
    }

    /// Build a module of the project again with `lake`, the Lake of the
    /// toolchain now. zan-dev removes the trace of the module first, so
    /// that Lake compiles it and writes its artifacts again. The build can
    /// fail, for example for a module that does not compile.
    fn rebuild(&mut self, lake: &Path, rng: &mut Rng) -> Result<Option<String>> {
        let names: Vec<String> = self
            .sources
            .keys()
            .filter(|name| self.removed.as_ref() != Some(*name))
            .cloned()
            .collect();
        let Some(module) = names.get(rng.below(names.len())).cloned() else {
            return Ok(None);
        };
        let trace = self
            .root
            .join(".lake/build/lib/lean")
            .join(self.files[&module].with_extension("trace"));
        let _ = fs::remove_file(&trace);
        let status = Command::new(lake)
            .arg("build")
            .arg(&module)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        self.generation += 1;
        Ok(Some(format!(
            "rebuild {module} (exit {})",
            status
                .code()
                .map_or_else(|| "signal".to_owned(), |code| code.to_string())
        )))
    }
}

/// The lakefile `bytes` with one more Lean option. A `lakefile.lean` gets a
/// comment.
fn edit_lakefile(path: &Path, bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes).into_owned();
    if path.extension().is_some_and(|e| e == "lean") {
        return format!("{text}{LAKEFILE_COMMENT_LEAN}").into_bytes();
    }
    let option = LEAN_OPTIONS
        .iter()
        .find(|option| {
            let key = option.split(' ').next().unwrap_or_default();
            !text.lines().any(|line| line.trim_start().starts_with(key))
        })
        .unwrap_or(&LEAN_OPTIONS[0]);
    match text.find("[leanOptions]") {
        Some(at) => {
            let end = text[at..].find('\n').map_or(text.len(), |n| at + n + 1);
            let mut out = text.clone();
            if end == text.len() && !text.ends_with('\n') {
                out.push('\n');
            }
            out.insert_str(end.min(out.len()), &format!("{option}\n"));
            out.into_bytes()
        }
        None => format!("{text}\n[leanOptions]\n{option}\n").into_bytes(),
    }
}

/// Add the `.lean` files below `root/dir` to `out`, without `.lake`, hidden
/// directories and the lakefile.
fn lean_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(root.join(dir))?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text.starts_with('.') {
            continue;
        }
        let rel = dir.join(&name);
        if entry.file_type()?.is_dir() {
            lean_files(root, &rel, out)?;
        } else if text.ends_with(".lean") && rel != Path::new("lakefile.lean") {
            out.push(rel);
        }
    }
    Ok(())
}

/// The module name of a file below the root of the package.
fn module_name(file: &Path) -> String {
    let stem = file.with_extension("");
    stem.components()
        .filter_map(|part| match part {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn is_core(module: &str) -> bool {
    let root = module.split('.').next().unwrap_or_default();
    CORE.contains(&root)
}

/// An `import` in a header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Import {
    module: String,
    all: bool,
    public: bool,
    meta: bool,
}

/// The header of a Lean file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Header {
    is_module: bool,
    imports: Vec<Import>,
    /// The byte offset of the end of the header.
    end: usize,
}

impl Header {
    fn modules(&self) -> Vec<String> {
        self.imports.iter().map(|i| i.module.clone()).collect()
    }

    /// The header as the language server writes it on the stdin of
    /// `lake setup-file`: `toJson header` of Lean, compressed, with the
    /// keys in order, and a newline.
    pub(crate) fn to_json_line(&self) -> Vec<u8> {
        let imports: Vec<Value> = self
            .imports
            .iter()
            .map(|import| {
                json!({
                    "importAll": import.all,
                    "isExported": !self.is_module || import.public,
                    "isMeta": import.meta,
                    "module": import.module,
                })
            })
            .collect();
        let header = json!({ "imports": imports, "isModule": self.is_module });
        let mut line = header.to_string().into_bytes();
        line.push(b'\n');
        line
    }
}

/// The words of a Lean file, without comments, with their byte offsets.
struct Words<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Iterator for Words<'a> {
    type Item = (&'a str, usize);

    fn next(&mut self) -> Option<(&'a str, usize)> {
        let bytes = self.text.as_bytes();
        loop {
            while self.at < bytes.len() && bytes[self.at].is_ascii_whitespace() {
                self.at += 1;
            }
            let rest = &bytes[self.at..];
            if rest.starts_with(b"--") {
                self.at += rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
            } else if rest.starts_with(b"/-") {
                let mut depth = 0usize;
                let mut i = 0;
                while i < rest.len() {
                    if rest[i..].starts_with(b"/-") {
                        depth += 1;
                        i += 2;
                    } else if rest[i..].starts_with(b"-/") {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                self.at += i;
            } else {
                break;
            }
        }
        if self.at >= bytes.len() {
            return None;
        }
        let start = self.at;
        let mut quoted = false;
        while self.at < bytes.len() {
            let rest = &self.text[self.at..];
            let c = rest.chars().next()?;
            if c == '«' {
                quoted = true;
            } else if c == '»' {
                quoted = false;
            } else if !quoted
                && (c.is_whitespace() || rest.starts_with("--") || rest.starts_with("/-"))
            {
                break;
            }
            self.at += c.len_utf8();
        }
        Some((&self.text[start..self.at], start))
    }
}

/// Read the header of a Lean file: `module`, `prelude` and the imports.
pub(crate) fn parse_header(text: &str) -> Header {
    let mut words = Words { text, at: 0 }.peekable();
    let mut header = Header {
        is_module: false,
        imports: Vec::new(),
        end: 0,
    };
    let end = |word: &str, at: usize| at + word.len();
    if let Some(&(word @ "module", at)) = words.peek() {
        header.is_module = true;
        header.end = end(word, at);
        words.next();
    }
    if let Some(&(word @ "prelude", at)) = words.peek() {
        header.end = end(word, at);
        words.next();
    }
    loop {
        let mut import = Import {
            module: String::new(),
            all: false,
            public: false,
            meta: false,
        };
        let mut word = words.next();
        if let Some(("public", _)) = word {
            import.public = true;
            word = words.next();
        }
        if let Some(("meta", _)) = word {
            import.meta = true;
            word = words.next();
        }
        if !matches!(word, Some(("import", _))) {
            break;
        }
        let mut word = words.next();
        if let Some(("all", _)) = word {
            import.all = true;
            word = words.next();
        }
        let Some((name, at)) = word else {
            break;
        };
        name.clone_into(&mut import.module);
        header.end = end(name, at);
        header.imports.push(import);
    }
    header
}

/// The offset of the start of the line after the header that ends at
/// `end`.
fn insert_point(text: &str, end: usize) -> usize {
    if end == 0 {
        return 0;
    }
    text[end..].find('\n').map_or(text.len(), |n| end + n + 1)
}

/// A small random generator (`SplitMix64`), so that a seed gives the same run
/// on each computer.
#[derive(Debug)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `n`, or 0 if `n` is 0.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the result is below n, which is a usize"
    )]
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

/// The answer of a program to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Answer {
    code: Option<i32>,
    stdout: Vec<u8>,
}

impl Answer {
    fn seal(&self) -> Seal {
        Seal {
            code: self.code,
            size: self.stdout.len(),
            hash: *blake3::hash(&self.stdout).as_bytes(),
        }
    }
}

/// The exit code and a hash of the stdout of an answer. The replay keeps
/// one for each request in each state of the project, and not the answer
/// itself: a Mathlib answer has many kilobytes, and zan-dev must stay small
/// (see [`LAKE_RSS`]). If a seal differs, the replay asks Lake again and
/// compares the full answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seal {
    code: Option<i32>,
    size: usize,
    hash: [u8; 32],
}

/// `true` if the call `run` of the proxy started Lake. `own_peak` is the
/// peak resident set of zan-dev before the call. A child gets this peak
/// too (see [`LAKE_RSS`]), so if it is not below [`LAKE_RSS`], the resident
/// set cannot tell, and the processor time decides.
fn ran_lake(run: &Run, own_peak: Option<u64>) -> bool {
    match (run.max_rss, own_peak) {
        (Some(rss), Some(own)) if own < LAKE_RSS => rss > LAKE_RSS,
        _ => run.cpu.is_some_and(|cpu| cpu > LAKE_CPU),
    }
}

/// The [`DEBUG`] line of the proxy in `stderr`, with no detail in
/// parentheses: `from the record`, `recorded`, or `not recorded: ` and the
/// reason.
fn outcome(stderr: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(stderr).ok()?;
    let line = text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(DEBUG_LINE))?;
    Some(line.split(" (").next().unwrap_or(line))
}

/// The [`DEBUG`] lines of the proxy about its native answer, each as a
/// kind and the time of zan in milliseconds: `answered`, `same`, `differs`,
/// or `declined: ` and the kind of the reason.
fn native_lines(stderr: &[u8]) -> Vec<(String, Option<f64>)> {
    let Ok(text) = std::str::from_utf8(stderr) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| line.strip_prefix(DEBUG_LINE)?.strip_prefix(NATIVE_LINE))
        .filter(|line| !line.starts_with(SPLIT_LINE))
        .map(|line| {
            let (what, time) = match line.rsplit_once(" (zan ") {
                Some((what, rest)) => (what, rest.strip_suffix(" ms)")),
                None => (line, None),
            };
            let kind = match what.strip_prefix("declined: ") {
                Some(why) => format!("declined: {}", why.split(':').next().unwrap_or(why)),
                None => what.to_owned(),
            };
            (kind, time.and_then(|t| t.parse().ok()))
        })
        .collect()
}

/// The start of the [`DEBUG`] line of the proxy, after [`NATIVE_LINE`],
/// with the time of each part of a native answer.
const SPLIT_LINE: &str = "split: ";

/// The time of each part of each native answer in `stderr`, in
/// milliseconds, from the lines `split: before 0.10, request 0.02, ...`.
fn native_split(stderr: &[u8]) -> Vec<(String, f64)> {
    let Ok(text) = std::str::from_utf8(stderr) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            line.strip_prefix(DEBUG_LINE)?
                .strip_prefix(NATIVE_LINE)?
                .strip_prefix(SPLIT_LINE)
        })
        .flat_map(|line| line.split(", "))
        .filter_map(|part| {
            let (name, ms) = part.rsplit_once(' ')?;
            Some((name.to_owned(), ms.parse().ok()?))
        })
        .collect()
}

/// The reasons of the native path to decline, from the [`DEBUG`] lines of
/// the proxy, each with no time and at most 300 bytes.
fn native_declines(stderr: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(stderr) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let why = line
                .strip_prefix(DEBUG_LINE)?
                .strip_prefix(NATIVE_LINE)?
                .strip_prefix("declined: ")?;
            let why = why.rsplit_once(" (zan ").map_or(why, |(why, _)| why);
            let mut end = why.len().min(300);
            while !why.is_char_boundary(end) {
                end -= 1;
            }
            Some(why[..end].to_owned())
        })
        .collect()
}

/// A difference between the proxy and Lake.
#[derive(Debug)]
struct Difference {
    step: usize,
    request: Request,
    lake: Answer,
    zan: Answer,
    zan_stderr: Vec<u8>,
    events: Vec<String>,
}

/// What the replay saw.
#[derive(Debug, Default)]
struct Tally {
    events: BTreeMap<&'static str, usize>,
    history: Vec<String>,
    lake: Vec<Duration>,
    hits: Vec<Duration>,
    misses: Vec<Duration>,
    repeats: usize,
    repeats_with_lake: usize,
    refreshed: usize,
    /// The requests that were to have an edit while the proxy ran.
    during_tries: usize,
    /// The edits that happened while the proxy ran.
    during: Vec<String>,
    /// What the proxy did with the requests, from its [`DEBUG`] lines.
    outcomes: BTreeMap<String, usize>,
    /// What the native path did, from its [`DEBUG`] lines.
    native: BTreeMap<String, usize>,
    /// The time that zan took for each native answer, in `check` and `on`
    /// mode, in milliseconds.
    native_ms: Vec<Duration>,
    /// The time that zan took to decline, in milliseconds.
    declined_ms: Vec<Duration>,
    /// The wall time of each request that the proxy answered with its
    /// native answer.
    native_answers: Vec<Duration>,
    /// The same times for each file.
    files: BTreeMap<PathBuf, FileTimes>,
    /// Each reason of the native path to decline, with its count.
    declines: BTreeMap<String, usize>,
    /// The time of each part of the native answers.
    split: Split,
    /// The native results of the requests with no edit while the proxy
    /// ran, for those that waited for [`SETTLE`] and for the others.
    settled: BTreeMap<String, usize>,
    unsettled: BTreeMap<String, usize>,
    /// The native answers that were the same as Lake's, by the text of
    /// `lean-toolchain`. Only these count toward a tag.
    same_by_tag: BTreeMap<String, usize>,
    differences: Vec<Difference>,
    /// The state and the content of the project before the first change.
    start: u64,
    start_content: u64,
    /// One record for each request.
    records: Vec<Record>,
}

/// One request of the run.
#[derive(Debug, Clone)]
struct Record {
    step: usize,
    request: Request,
    /// The text of `lean-toolchain`.
    tag: String,
    /// The count of changes of the project before the request.
    change: usize,
    /// [`Project::state`] before the request.
    state: u64,
    /// [`Project::content`] before the request.
    content: u64,
    /// [`REPLAY`] for the random changes, or the kind of the edit of the
    /// round of [`sweep`].
    edit: &'static str,
    /// The native result ([`native_lines`]), `-` with none, or `during` for
    /// a request with an edit while the proxy ran.
    outcome: String,
}

/// How far the native answers that were the same as Lake's spread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Spread {
    /// The distinct files.
    files: usize,
    /// The distinct (state, file) pairs.
    pairs: usize,
    /// The distinct (content, file) pairs with a content other than the
    /// first one. A touch or a rebuild does not make a new one.
    edited: usize,
    /// The (state, file) pairs that differ from another pair only by
    /// touches and rebuilds.
    touched: usize,
}

/// The times of each part of the native answers, in the order of the
/// parts.
#[derive(Debug, Default)]
struct Split(Vec<(String, Vec<Duration>)>);

impl Split {
    fn add(&mut self, part: &str, took: Duration) {
        if let Some(i) = self.0.iter().position(|(name, _)| name == part) {
            self.0[i].1.push(took);
        } else {
            self.0.push((part.to_owned(), vec![took]));
        }
    }

    fn to_json(&self) -> Value {
        self.0
            .iter()
            .map(|(part, times)| {
                let times = Samples::new(times.iter().copied()).to_json();
                json!({ "part": part, "ms": times })
            })
            .collect()
    }

    /// The median of each part, as `part 1.25 ms, part 0.50 ms`.
    fn text(&self) -> String {
        let parts: Vec<String> = self
            .0
            .iter()
            .map(|(part, times)| {
                let times = Samples::new(times.iter().copied());
                format!("{part} {}", measure::ms_text(times.median()))
            })
            .collect();
        parts.join(", ")
    }
}

/// The times of the requests for one file.
#[derive(Debug, Default)]
struct FileTimes {
    /// The runs of Lake.
    lake: Vec<Duration>,
    /// The time that zan took for each native answer.
    native: Vec<Duration>,
    /// The time that zan took to decline.
    declined: Vec<Duration>,
    /// The wall time of each native answer of the proxy.
    answers: Vec<Duration>,
    /// The time of each part of the native answers.
    split: Split,
}

impl Tally {
    /// `true` if the call `run` of the proxy started Lake: from its
    /// [`DEBUG`] line, which is counted, or else from [`ran_lake`].
    fn ran_lake(&mut self, file: &Path, run: &Run, own_peak: Option<u64>) -> bool {
        let times = self.files.entry(file.to_owned()).or_default();
        for (kind, ms) in native_lines(&run.stderr) {
            let took = ms.map(|ms| Duration::from_secs_f64(ms / 1000.0));
            if kind.starts_with("declined") {
                self.declined_ms.extend(took);
                times.declined.extend(took);
            } else {
                self.native_ms.extend(took);
                times.native.extend(took);
            }
            *self.native.entry(kind).or_default() += 1;
        }
        for why in native_declines(&run.stderr) {
            *self.declines.entry(why).or_default() += 1;
        }
        for (part, ms) in native_split(&run.stderr) {
            let took = Duration::from_secs_f64(ms.max(0.0) / 1000.0);
            self.split.add(&part, took);
            times.split.add(&part, took);
        }
        match outcome(&run.stderr) {
            Some(outcome) => {
                *self.outcomes.entry(outcome.to_owned()).or_default() += 1;
                if outcome == NATIVE_ANSWERED {
                    self.native_answers.push(run.wall);
                    times.answers.push(run.wall);
                }
                outcome != FROM_RECORD && outcome != NATIVE_ANSWERED
            }
            None => ran_lake(run, own_peak),
        }
    }

    /// Count the native results in `stderr` of a request with no edit
    /// while the proxy ran, with the Lean `tag` of the project, and if the
    /// request waited for [`SETTLE`].
    fn count_native(&mut self, stderr: &[u8], tag: &str, settled: bool) {
        for (kind, _) in native_lines(stderr) {
            if kind == NATIVE_SAME {
                *self.same_by_tag.entry(tag.to_owned()).or_default() += 1;
            }
            let line = if settled {
                &mut self.settled
            } else {
                &mut self.unsettled
            };
            *line.entry(kind).or_default() += 1;
        }
    }

    /// Keep the time of a run of Lake for `file`.
    fn lake_run(&mut self, file: &Path, wall: Duration) {
        self.lake.push(wall);
        self.files
            .entry(file.to_owned())
            .or_default()
            .lake
            .push(wall);
    }

    /// Keep the record of `request` at `step`, with the native result in
    /// `stderr`, or `during` with `during`.
    fn record(&mut self, step: usize, request: &Request, at: At<'_>, stderr: &[u8], during: bool) {
        let outcome = if during {
            "during".to_owned()
        } else {
            native_lines(stderr)
                .into_iter()
                .next()
                .map_or_else(|| "-".to_owned(), |(kind, _)| kind)
        };
        self.records.push(Record {
            step,
            request: request.clone(),
            tag: at.tag.to_owned(),
            change: at.change,
            state: at.state,
            content: at.content,
            edit: at.edit,
            outcome,
        });
    }

    /// Count the call `run` of the proxy for `request` at `step`, with the
    /// edit `text` while it ran.
    fn edit_during(
        &mut self,
        step: usize,
        request: &Request,
        at: At<'_>,
        run: &Run,
        own_peak: Option<u64>,
        text: &str,
    ) {
        self.history.push(format!("{step}: during the run: {text}"));
        self.during.push(format!("{step}: {text}"));
        self.record(step, request, at, &run.stderr, true);
        self.ran_lake(&request.file, run, own_peak);
        self.misses.push(run.wall);
    }

    /// Count the call `run` of the proxy for `file`, as an answer from the
    /// record or a run of Lake. `repeat` is `true` for a file that was asked
    /// for with no change since.
    fn count_run(&mut self, file: &Path, run: &Run, own_peak: Option<u64>, repeat: bool) {
        let ran_lake = self.ran_lake(file, run, own_peak);
        if repeat {
            self.repeats += 1;
            self.repeats_with_lake += usize::from(ran_lake);
        }
        if ran_lake {
            self.misses.push(run.wall);
        } else {
            self.hits.push(run.wall);
        }
    }

    /// The spread of the native answers that were the same as Lake's.
    fn same_spread(&self) -> Spread {
        let same = || self.records.iter().filter(|r| r.outcome == NATIVE_SAME);
        let files: BTreeSet<&Path> = same().map(|r| r.request.file.as_path()).collect();
        let pairs: BTreeSet<(u64, &Path)> = same()
            .map(|r| (r.state, r.request.file.as_path()))
            .collect();
        let contents: BTreeSet<(u64, &Path)> = same()
            .map(|r| (r.content, r.request.file.as_path()))
            .collect();
        let edited = contents
            .iter()
            .filter(|(content, _)| *content != self.start_content)
            .count();
        Spread {
            files: files.len(),
            pairs: pairs.len(),
            edited,
            touched: pairs.len().saturating_sub(contents.len()),
        }
    }

    /// The records as compact JSON: a table of the files and one of the
    /// tags, and one row for each request.
    fn records_json(&self) -> Value {
        let mut files: Vec<String> = Vec::new();
        let mut tags: Vec<&str> = Vec::new();
        let mut rows = Vec::with_capacity(self.records.len());
        for r in &self.records {
            let file = r.request.file.display().to_string();
            let file = files.iter().position(|f| *f == file).unwrap_or_else(|| {
                files.push(file);
                files.len() - 1
            });
            let tag = tags.iter().position(|t| *t == r.tag).unwrap_or_else(|| {
                tags.push(&r.tag);
                tags.len() - 1
            });
            rows.push(json!([
                r.step,
                file,
                tag,
                r.change,
                format!("{:016x}", r.state),
                format!("{:016x}", r.content),
                r.outcome,
                u8::from(r.request.no_build),
                r.edit,
            ]));
        }
        json!({
            "start": format!("{:016x}", self.start),
            "start_content": format!("{:016x}", self.start_content),
            "columns": ["step", "file", "tag", "change", "state", "content", "outcome", "no_build", "edit"],
            "files": files,
            "tags": tags,
            "rows": rows,
        })
    }

    /// The count of native answers that were not the answer of Lake.
    fn native_differences(&self) -> usize {
        self.native.get(NATIVE_DIFFERS).copied().unwrap_or(0)
    }

    /// Show and keep a difference at `step` between the answer `lake` of
    /// Lake and the answer `zan` of the proxy, with the last changes.
    fn difference(
        &mut self,
        step: usize,
        request: &Request,
        lake: &Answer,
        zan: Answer,
        zan_stderr: Vec<u8>,
    ) {
        let start = self.history.len().saturating_sub(5);
        eprintln!(
            "difference at step {step}: {} {}: Lake exit {:?} with {} bytes, zan exit {:?} with {} bytes, after: {}",
            request.file.display(),
            if request.no_build { "--no-build" } else { "" },
            lake.code,
            lake.stdout.len(),
            zan.code,
            zan.stdout.len(),
            self.history[start..].join("; "),
        );
        self.differences.push(Difference {
            step,
            request: request.clone(),
            lake: lake.clone(),
            zan,
            zan_stderr,
            events: self.history[start..].to_vec(),
        });
    }

    fn progress(&self, done: usize, requests: usize) {
        let hits = Samples::new(self.hits.iter().copied());
        eprintln!(
            "{done}/{requests}: {} differences, {} hits (median {}), Lake ran {} times",
            self.differences.len(),
            hits.len(),
            measure::ms_text(hits.median()),
            self.lake.len(),
        );
    }
}

/// Where the project is at a request: its Lean tag, the count of changes
/// before it, its state and its content, and the kind of the edit before
/// it.
#[derive(Debug, Clone, Copy)]
struct At<'a> {
    tag: &'a str,
    change: usize,
    state: u64,
    content: u64,
    edit: &'static str,
}

/// The index of a request in `requests`, at random. With the other
/// toolchain, only a file that needs no dependency can be asked for, and
/// `None` if there is none.
fn pick(project: &Project, requests: &[Request], rng: &mut Rng) -> Result<Option<usize>> {
    let alternative = project.on_alternative()?;
    let allowed: Vec<usize> = (0..requests.len())
        .filter(|&i| !alternative || project.is_light(&module_name(&requests[i].file)))
        .collect();
    Ok(allowed.get(rng.below(allowed.len())).copied())
}

/// Runs the real Lake and the proxy.
#[derive(Debug)]
struct Runner {
    project: PathBuf,
    proxy: PathBuf,
    zan: PathBuf,
    /// The real `lake` of each toolchain, by the contents of
    /// `lean-toolchain`.
    lakes: HashMap<String, PathBuf>,
    /// The value of [`NATIVE`] for the proxy.
    native: Option<String>,
}

impl Runner {
    fn command(&self, program: &Path, request: &Request) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.project)
            .arg("setup-file")
            .arg(&request.file)
            .arg("-");
        if request.no_build {
            command.args(NO_BUILD);
        }
        command
    }

    /// The real `lake` of the toolchain of the project now.
    fn real_lake(&mut self) -> Result<PathBuf> {
        let toolchain = fs::read_to_string(self.project.join("lean-toolchain"))?;
        if let Some(lake) = self.lakes.get(&toolchain) {
            return Ok(lake.clone());
        }
        let mut command = Command::new(&self.zan);
        command
            .args(["toolchain", "which", "lake"])
            .current_dir(&self.project);
        let lake = measure::output(command)
            .map(|text| PathBuf::from(text.trim()))
            .ok_or_else(|| format!("`zan toolchain which lake` failed for {}", toolchain.trim()))?;
        self.lakes.insert(toolchain, lake.clone());
        Ok(lake)
    }

    fn lake(&mut self, request: &Request, header: &[u8]) -> Result<(Answer, Run)> {
        let lake = self.real_lake()?;
        let run = measure::run(&mut self.command(&lake, request), Some(header), true)?;
        let answer = Answer {
            code: run.code,
            stdout: run.stdout.clone(),
        };
        Ok((answer, run))
    }

    fn zan(&self, request: &Request, header: &[u8]) -> Result<(Answer, Run)> {
        let mut command = self.command(&self.proxy, request);
        command.env(DEBUG, "1");
        if let Some(mode) = &self.native {
            command.env(NATIVE, mode);
        }
        let run = measure::run(&mut command, Some(header), true)?;
        let answer = Answer {
            code: run.code,
            stdout: run.stdout.clone(),
        };
        Ok((answer, run))
    }
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let options = parse_options(args)?;
    let mut project = Project::open(&options.project, &options.files, options.toolchain.clone())?;
    let requests = project.requests();
    let mut runner = Runner {
        project: options.project.clone(),
        proxy: options.lake.clone(),
        zan: fs::canonicalize(&options.lake)?,
        lakes: HashMap::new(),
        native: options.native.clone(),
    };
    let load_before = measure::load();
    println!(
        "seed {} (run again with --seed {})",
        options.seed, options.seed
    );
    if options.sweep == 0 {
        println!(
            "{}: {} files, {} requests, a change every {} requests on average, load {}",
            options.project.display(),
            project.sources.len(),
            options.requests,
            options.edit_every,
            measure::load_text(load_before),
        );
    } else {
        println!(
            "{}: load {}",
            options.project.display(),
            measure::load_text(load_before),
        );
    }
    let mut rng = Rng(options.seed);
    let tally = if options.sweep > 0 {
        sweep::sweep(&options, &mut project, &mut runner, &mut rng)?
    } else {
        replay(&options, &mut project, &requests, &mut runner, &mut rng)?
    };
    drop(project);
    let load_after = measure::load();
    let report = report(&options, &tally, &runner, load_before, load_after);
    print_summary(&tally, load_after);
    if let Some(out) = &options.out {
        fs::write(out, serde_json::to_string_pretty(&report)? + "\n")?;
        println!("wrote {}", out.display());
    }
    if !tally.differences.is_empty() {
        return Err(format!(
            "the proxy and Lake gave {} different answers",
            tally.differences.len()
        )
        .into());
    }
    if tally.native_differences() > 0 {
        return Err(format!(
            "the native answer and Lake gave {} different answers",
            tally.native_differences()
        )
        .into());
    }
    if options.check_changes && options.sweep == 0 {
        check_changes(&tally.events, options.requests)?;
    }
    Ok(())
}

/// With `--check-changes`: at least one change for each
/// [`REQUESTS_PER_CHANGE`] requests, and each kind in `events` at least once.
fn check_changes(events: &BTreeMap<&'static str, usize>, requests: usize) -> Result<()> {
    let missing: Vec<&str> = events
        .iter()
        .filter(|&(_, &n)| n == 0)
        .map(|(name, _)| *name)
        .collect();
    if !missing.is_empty() {
        return Err(format!("no change of the kinds {}", missing.join(", ")).into());
    }
    let changes: usize = events.values().sum();
    if changes * REQUESTS_PER_CHANGE < requests {
        return Err(format!(
            "{changes} changes in {requests} requests: fewer than one for each {REQUESTS_PER_CHANGE}"
        )
        .into());
    }
    Ok(())
}

fn replay(
    options: &Options,
    project: &mut Project,
    requests: &[Request],
    runner: &mut Runner,
    rng: &mut Rng,
) -> Result<Tally> {
    let mut tally = Tally {
        start: project.state(),
        start_content: project.content(),
        ..Tally::default()
    };
    let mut answers: HashMap<(usize, u64, u64), Seal> = HashMap::new();
    let mut warned = false;
    let mut asked: HashMap<usize, usize> = HashMap::new();
    let mut epoch = 0usize;
    let possible = project.possible();
    for event in &possible {
        tally.events.insert(event.name(), 0);
    }
    // The end of the last write to the project.
    let mut quiet = Instant::now();
    for step in 0..options.requests {
        if rng.below(options.edit_every) == 0
            && change(project, runner, rng, &possible, &mut tally, step)?
        {
            epoch += 1;
            quiet = Instant::now();
        }
        let Some(index) = pick(project, requests, rng)? else {
            // No file can be asked for with the other toolchain. Go back.
            project.change(Event::Toolchain, rng)?;
            epoch += 1;
            quiet = Instant::now();
            continue;
        };
        let request = &requests[index];
        let text = project.text_of(&request.file)?;
        let header = parse_header(&text).to_json_line();
        let mut hasher = DefaultHasher::new();
        header.hash(&mut hasher);
        let key = (index, hasher.finish(), project.state());
        let tag = project.toolchain_now()?;
        let at = At {
            tag: &tag,
            change: epoch,
            state: key.2,
            content: project.content(),
            edit: REPLAY,
        };
        if let Entry::Vacant(entry) = answers.entry(key) {
            let (answer, run) = runner.lake(request, &header)?;
            quiet = Instant::now();
            tally.lake_run(&request.file, run.wall);
            entry.insert(answer.seal());
        }
        let own_peak = measure::own_peak();
        warn_peak(&mut warned, own_peak, step);
        let during = options.edit_during > 0 && rng.below(options.edit_during) == 0;
        let (zan, run) = if during {
            tally.during_tries += 1;
            let (zan, run, edit) = zan_with_edit(runner, project, request, &header, rng)?;
            if let Some(text) = edit {
                // The answer comes from the project before and after the
                // edit. The next requests show if the proxy kept it.
                tally.edit_during(step, request, at, &run, own_peak, &text);
                epoch += 1;
                asked.insert(index, epoch);
                quiet = Instant::now();
                continue;
            }
            (zan, run)
        } else {
            let settle = options.settle > 0 && rng.below(options.settle) == 0;
            zan_settled(
                runner,
                request,
                &header,
                &mut tally,
                &tag,
                settle.then_some(quiet),
            )?
        };
        quiet = Instant::now();
        tally.record(step, request, at, &run.stderr, false);
        let repeat = asked.insert(index, epoch) == Some(epoch);
        tally.count_run(&request.file, &run, own_peak, repeat);
        if answers[&key] != zan.seal() {
            let (fresh, lake_run) = runner.lake(request, &header)?;
            quiet = Instant::now();
            tally.lake_run(&request.file, lake_run.wall);
            if fresh == zan {
                tally.refreshed += 1;
            } else {
                tally.difference(step, request, &fresh, zan, run.stderr);
            }
            answers.insert(key, fresh.seal());
        }
        if (step + 1) % 500 == 0 {
            tally.progress(step + 1, options.requests);
        }
    }
    Ok(tally)
}

/// Tell once that zan-dev itself uses as much memory as Lake, so that from
/// `step` the memory of a run does not tell if the proxy ran Lake.
fn warn_peak(warned: &mut bool, own_peak: Option<u64>, step: usize) {
    if !*warned && own_peak.is_some_and(|own| own >= LAKE_RSS) {
        *warned = true;
        eprintln!(
            "zan-dev uses more than {} MB: from step {step}, the processor time tells if the proxy ran Lake",
            LAKE_RSS >> 20
        );
    }
}

/// Run the proxy for `request` in the project with the Lean `tag`, and
/// count its native answer. With `quiet`, first wait until `SETTLE` has gone
/// by since that last write to the project.
fn zan_settled(
    runner: &Runner,
    request: &Request,
    header: &[u8],
    tally: &mut Tally,
    tag: &str,
    quiet: Option<Instant>,
) -> Result<(Answer, Run)> {
    if let Some(quiet) = quiet {
        std::thread::sleep((quiet + SETTLE).saturating_duration_since(Instant::now()));
    }
    let (zan, run) = runner.zan(request, header)?;
    tally.count_native(&run.stderr, tag, quiet.is_some());
    Ok((zan, run))
}

/// Make a change of a kind in `possible` at random, and keep it in `tally`.
/// `false` if no change was possible in 10 tries.
fn change(
    project: &mut Project,
    runner: &mut Runner,
    rng: &mut Rng,
    possible: &[Event],
    tally: &mut Tally,
    step: usize,
) -> Result<bool> {
    // A kind that is not possible now, such as the other toolchain for a
    // file that needs a dependency, gives another try.
    for _ in 0..10 {
        let event = possible[rng.below(possible.len())];
        let text = if event == Event::Rebuild {
            let lake = runner.real_lake()?;
            project.rebuild(&lake, rng)?
        } else {
            project.change(event, rng)?
        };
        if let Some(text) = text {
            *tally.events.entry(event.name()).or_default() += 1;
            tally.history.push(format!("{step}: {text}"));
            return Ok(true);
        }
    }
    Ok(false)
}

/// Run the proxy for `request`, and edit the imports or the body of a source
/// 100 to 1000 ms after the start, if the proxy still runs then. The text of
/// the edit, or `None` if the proxy ended first or no edit was possible.
fn zan_with_edit(
    runner: &Runner,
    project: &mut Project,
    request: &Request,
    header: &[u8],
    rng: &mut Rng,
) -> Result<(Answer, Run, Option<String>)> {
    let delay = Duration::from_millis(100 + rng.below(900) as u64);
    let event = if rng.below(2) == 0 {
        Event::Import
    } else {
        Event::Body
    };
    std::thread::scope(|scope| {
        let call = scope.spawn(|| runner.zan(request, header).map_err(|e| e.to_string()));
        let until = Instant::now() + delay;
        while !call.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let edit = if call.is_finished() {
            None
        } else {
            project.change(event, rng)?
        };
        let (answer, run) = call
            .join()
            .map_err(|_| "the call of the proxy panicked")??;
        Ok((answer, run, edit))
    })
}

fn lossy(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.chars().take(4000).collect()
}

fn report(
    options: &Options,
    tally: &Tally,
    runner: &Runner,
    load_before: Option<[f64; 3]>,
    load_after: Option<[f64; 3]>,
) -> Value {
    let lakes: BTreeMap<String, Value> = runner
        .lakes
        .iter()
        .map(|(toolchain, lake)| {
            let version = measure::version(lake, &options.project);
            (
                toolchain.trim().to_owned(),
                json!({ "lake": lake, "version": version }),
            )
        })
        .collect();
    let differences: Vec<Value> = tally
        .differences
        .iter()
        .map(|d| {
            json!({
                "step": d.step,
                "file": d.request.file,
                "no_build": d.request.no_build,
                "lake": { "code": d.lake.code, "stdout": lossy(&d.lake.stdout) },
                "zan": { "code": d.zan.code, "stdout": lossy(&d.zan.stdout), "stderr": lossy(&d.zan_stderr) },
                "events": d.events,
            })
        })
        .collect();
    let files: BTreeMap<String, Value> = tally
        .files
        .iter()
        .map(|(file, times)| {
            let samples = |list: &[Duration]| Samples::new(list.iter().copied()).to_json();
            (
                file.display().to_string(),
                json!({
                    "lake": samples(&times.lake),
                    "native_zan": samples(&times.native),
                    "declined_zan": samples(&times.declined),
                    "native_answers": samples(&times.answers),
                    "native_split": times.split.to_json(),
                }),
            )
        })
        .collect();
    let spread = tally.same_spread();
    json!({
        "seed": options.seed,
        "project": options.project,
        "requests": options.requests,
        "edit_every": options.edit_every,
        "machine": measure::machine(),
        "load_before": measure::load_json(load_before),
        "load_after": measure::load_json(load_after),
        "loaded": measure::is_loaded(load_before) || measure::is_loaded(load_after),
        "zan": measure::version(&runner.zan, &options.project),
        "toolchains": lakes,
        "events": tally.events,
        "lake_runs_ms": Samples::new(tally.lake.iter().copied()).to_json(),
        "hits_ms": Samples::new(tally.hits.iter().copied()).to_json(),
        "misses_ms": Samples::new(tally.misses.iter().copied()).to_json(),
        "repeats": tally.repeats,
        "repeats_with_lake": tally.repeats_with_lake,
        "refreshed": tally.refreshed,
        "edit_during": options.edit_during,
        "during_tries": tally.during_tries,
        "edits_during_run": tally.during,
        "outcomes": tally.outcomes,
        "native": options.native,
        "native_outcomes": tally.native,
        "native_zan_ms": Samples::new(tally.native_ms.iter().copied()).to_json(),
        "declined_zan_ms": Samples::new(tally.declined_ms.iter().copied()).to_json(),
        "native_answers_ms": Samples::new(tally.native_answers.iter().copied()).to_json(),
        "files_ms": files,
        "native_declines": tally.declines,
        "native_split_ms": tally.split.to_json(),
        "settle": options.settle,
        "sweep": options.sweep,
        "bound": options.bound,
        "native_settled": tally.settled,
        "native_unsettled": tally.unsettled,
        "native_same_by_tag": tally.same_by_tag,
        "native_same_spread": {
            "files": spread.files,
            "pairs": spread.pairs,
            "edited_pairs": spread.edited,
            "touched_pairs": spread.touched,
        },
        "differences": differences,
        "history": tally.history,
        "records": tally.records_json(),
    })
}

fn print_summary(tally: &Tally, load_after: Option<[f64; 3]>) {
    let events: Vec<String> = tally
        .events
        .iter()
        .map(|(name, n)| format!("{name} {n}"))
        .collect();
    let lake = Samples::new(tally.lake.iter().copied());
    let hits = Samples::new(tally.hits.iter().copied());
    let misses = Samples::new(tally.misses.iter().copied());
    println!("changes: {}", events.join(", "));
    println!(
        "lake setup-file: {} runs, median {}, 95% {}",
        lake.len(),
        measure::ms_text(lake.median()),
        measure::ms_text(lake.quantile(0.95)),
    );
    println!(
        "proxy from the record: {} answers, median {}, 95% {}, max {}",
        hits.len(),
        measure::ms_text(hits.median()),
        measure::ms_text(hits.quantile(0.95)),
        measure::ms_text(hits.quantile(1.0)),
    );
    println!(
        "proxy that ran Lake: {} answers, median {}",
        misses.len(),
        measure::ms_text(misses.median()),
    );
    println!(
        "repeats: {}, of which {} ran Lake; answers of Lake that changed with no change of the files (a build ran in between): {}",
        tally.repeats, tally.repeats_with_lake, tally.refreshed
    );
    if tally.during_tries > 0 {
        println!(
            "edits while the proxy ran Lake: {} of {} tries",
            tally.during.len(),
            tally.during_tries
        );
    }
    if !tally.outcomes.is_empty() {
        let outcomes: Vec<String> = tally
            .outcomes
            .iter()
            .map(|(outcome, n)| format!("{outcome} {n}"))
            .collect();
        println!("the proxy says: {}", outcomes.join(", "));
    }
    if !tally.native.is_empty() {
        let native: Vec<String> = tally
            .native
            .iter()
            .map(|(kind, n)| format!("{kind} {n}"))
            .collect();
        let zan = Samples::new(tally.native_ms.iter().copied());
        let declined = Samples::new(tally.declined_ms.iter().copied());
        let answers = Samples::new(tally.native_answers.iter().copied());
        println!("native: {}", native.join(", "));
        println!(
            "native answers in zan: {}, median {}, 95% {}; declines: median {}; native answers of the proxy: {}, median {}, 95% {}",
            zan.len(),
            measure::ms_text(zan.median()),
            measure::ms_text(zan.quantile(0.95)),
            measure::ms_text(declined.median()),
            answers.len(),
            measure::ms_text(answers.median()),
            measure::ms_text(answers.quantile(0.95)),
        );
        print_counts("native with no wait", &tally.unsettled);
        print_counts("native after a wait of 2.1 s", &tally.settled);
        print_counts("native same as Lake, by toolchain", &tally.same_by_tag);
        let spread = tally.same_spread();
        println!(
            "{} distinct (state, file) pairs with a same answer, in {} files; {} edited (content, file) pairs, and {} pairs only after a touch or a rebuild",
            spread.pairs, spread.files, spread.edited, spread.touched
        );
        print_files(tally);
        print_split(tally);
        print_declines(tally);
    }
    println!(
        "differences: {}, load after {}",
        tally.differences.len(),
        measure::load_text(load_after)
    );
}

/// One line for each file: the median times of Lake, of zan for a native
/// answer and to decline, and of the proxy when it gave its native answer.
fn print_files(tally: &Tally) {
    for (file, times) in &tally.files {
        let lake = Samples::new(times.lake.iter().copied());
        let native = Samples::new(times.native.iter().copied());
        let declined = Samples::new(times.declined.iter().copied());
        let answers = Samples::new(times.answers.iter().copied());
        println!(
            "  {}: Lake {} runs, median {}; zan {}, median {}; declined {}, median {}; proxy {}, median {}",
            file.display(),
            lake.len(),
            measure::ms_text(lake.median()),
            native.len(),
            measure::ms_text(native.median()),
            declined.len(),
            measure::ms_text(declined.median()),
            answers.len(),
            measure::ms_text(answers.median()),
        );
        if !times.split.0.is_empty() {
            println!("    split: {}", times.split.text());
        }
    }
}

/// One line `what: key n, key n`, if `counts` has a key.
fn print_counts(what: &str, counts: &BTreeMap<String, usize>) {
    if !counts.is_empty() {
        let counts: Vec<String> = counts.iter().map(|(k, n)| format!("{k} {n}")).collect();
        println!("{what}: {}", counts.join(", "));
    }
}

/// The median time of each part of a native answer.
fn print_split(tally: &Tally) {
    if !tally.split.0.is_empty() {
        println!("native split, median of each part: {}", tally.split.text());
    }
}

/// The 20 most frequent reasons of the native path to decline.
fn print_declines(tally: &Tally) {
    let mut declines: Vec<(&String, &usize)> = tally.declines.iter().collect();
    declines.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    for (why, n) in declines.into_iter().take(20) {
        println!("  declined {n}: {why}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_are_read() {
        let text = "/- Copyright -/\nmodule\n\npublic import A.B -- note\nimport all C\nmeta import D\n\npublic section\n";
        let header = parse_header(text);
        assert!(header.is_module);
        assert_eq!(header.modules(), ["A.B", "C", "D"]);
        assert!(header.imports[0].public && header.imports[1].all && header.imports[2].meta);
        assert_eq!(
            &text[..header.end],
            "/- Copyright -/\nmodule\n\npublic import A.B -- note\nimport all C\nmeta import D"
        );
        assert_eq!(
            String::from_utf8(header.to_json_line()).unwrap(),
            concat!(
                r#"{"imports":[{"importAll":false,"isExported":true,"isMeta":false,"module":"A.B"},"#,
                r#"{"importAll":true,"isExported":false,"isMeta":false,"module":"C"},"#,
                r#"{"importAll":false,"isExported":false,"isMeta":true,"module":"D"}],"isModule":true}"#,
                "\n"
            )
        );
    }

    #[test]
    fn outcomes_come_from_the_last_debug_line() {
        assert_eq!(
            outcome(b"lake: note\nzan: setup-file: not recorded: source (a source changed while Lake ran)\n"),
            Some("not recorded: source")
        );
        assert_eq!(
            outcome(b"zan: setup-file: from the record\n"),
            Some(FROM_RECORD)
        );
        assert_eq!(outcome(b"error: unknown module\n"), None);
    }

    #[test]
    fn native_lines_are_counted_by_kind() {
        let stderr = b"zan: setup-file: native: declined: trace: Mathlib.A: Builds (zan 3.5 ms)\n\
            zan: setup-file: recorded\n\
            zan: setup-file: native: same (zan 12.0 ms)\n\
            zan: setup-file: native: split: before 0.50, request 0.02, stat again 1.25\n\
            zan: setup-file: native: answered (zan 8.25 ms)\n";
        assert_eq!(
            native_lines(stderr),
            [
                ("declined: trace".to_owned(), Some(3.5)),
                ("same".to_owned(), Some(12.0)),
                ("answered".to_owned(), Some(8.25)),
            ]
        );
        let answered = b"zan: setup-file: native: answered (zan 8.25 ms)\n";
        assert_eq!(outcome(answered), Some(NATIVE_ANSWERED));
        let mut tally = Tally::default();
        let run = Run {
            wall: Duration::from_millis(400),
            cpu: None,
            max_rss: None,
            code: Some(0),
            stdout: Vec::new(),
            stderr: stderr.to_vec(),
        };
        assert!(!tally.ran_lake(Path::new("A.lean"), &run, None));
        assert_eq!(tally.native_ms.len(), 2);
        assert_eq!(tally.files[Path::new("A.lean")].native.len(), 2);
        assert_eq!(tally.declined_ms.len(), 1);
        assert_eq!(tally.declines["trace: Mathlib.A: Builds"], 1);
        assert_eq!(tally.native_differences(), 0);
        let parts: Vec<&str> = tally.split.0.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(parts, ["before", "request", "stat again"]);
        assert_eq!(tally.split.0[2].1.len(), 1);
        assert!((tally.split.0[2].1[0].as_secs_f64() - 0.00125).abs() < 1e-9);
        assert_eq!(tally.files[Path::new("A.lean")].split.0.len(), 3);
        let tag = "leanprover/lean4:v4.37.0";
        tally.count_native(stderr, tag, false);
        tally.count_native(answered, tag, true);
        tally.count_native(b"zan: setup-file: native: same (zan 1.0 ms)\n", tag, true);
        assert_eq!(tally.unsettled["declined: trace"], 1);
        assert_eq!(tally.unsettled["same"], 1);
        assert_eq!(tally.settled["answered"], 1);
        assert_eq!(tally.settled["same"], 1);
        assert_eq!(tally.same_by_tag[tag], 2);
        assert_eq!(tally.same_by_tag.len(), 1);
    }

    #[test]
    fn the_spread_counts_distinct_states_and_files() {
        let mut tally = Tally {
            start: 1,
            start_content: 10,
            ..Tally::default()
        };
        let same = b"zan: setup-file: native: same (zan 1.0 ms)\n";
        let declined = b"zan: setup-file: native: declined: trace: A: Builds (zan 1.0 ms)\n";
        let tag = "leanprover/lean4:v4.37.1";
        let request = |file: &str| Request {
            file: PathBuf::from(file),
            no_build: false,
        };
        let at = |change, state, content| At {
            tag,
            change,
            state,
            content,
            edit: REPLAY,
        };
        // A.lean in the first state two times, after a touch, after an
        // edit, and after the edit and a touch.
        tally.record(0, &request("A.lean"), at(0, 1, 10), same, false);
        tally.record(1, &request("A.lean"), at(0, 1, 10), same, false);
        tally.record(2, &request("A.lean"), at(1, 2, 10), same, false);
        tally.record(3, &request("A.lean"), at(2, 3, 20), same, false);
        tally.record(4, &request("A.lean"), at(3, 4, 20), same, false);
        // B.lean only declines, or has an edit while the proxy ran.
        tally.record(5, &request("B.lean"), at(3, 4, 20), declined, false);
        tally.record(6, &request("B.lean"), at(3, 4, 20), same, true);
        // C.lean in the first state, and in the content of the edit with
        // other touches.
        tally.record(7, &request("C.lean"), at(3, 1, 10), same, false);
        tally.record(8, &request("C.lean"), at(4, 5, 20), same, false);
        assert_eq!(
            tally.same_spread(),
            Spread {
                files: 2,
                pairs: 6,
                edited: 2,
                touched: 2,
            }
        );
        let json = tally.records_json();
        assert_eq!(json["files"], json!(["A.lean", "B.lean", "C.lean"]));
        assert_eq!(json["tags"], json!([tag]));
        assert_eq!(json["start"], "0000000000000001");
        assert_eq!(json["start_content"], "000000000000000a");
        assert_eq!(
            json["rows"][3],
            json!([
                3,
                0,
                0,
                2,
                "0000000000000003",
                "0000000000000014",
                "same",
                0,
                "replay"
            ])
        );
        assert_eq!(json["rows"][5][6], "declined: trace");
        assert_eq!(json["rows"][6][6], "during");
    }

    #[test]
    fn plain_files_export_their_imports() {
        let header =
            parse_header("import Mathlib.Data.Nat\n/-! doc -/\ntheorem t : True := trivial\n");
        assert!(!header.is_module);
        assert_eq!(header.modules(), ["Mathlib.Data.Nat"]);
        assert!(
            String::from_utf8(header.to_json_line())
                .unwrap()
                .contains(r#""isExported":true"#)
        );
        assert_eq!(parse_header("def x := 1\n").imports, []);
    }

    #[test]
    fn an_import_goes_after_the_header() {
        let source = Source {
            original: "import A\n\ndef x := 1\n".to_owned(),
            import: Some("B".to_owned()),
            body: 1,
        };
        assert_eq!(
            source.text(),
            format!("import A\nimport B\n\ndef x := 1\n{}", BODIES[1])
        );
        let source = Source {
            original: "def x := 1".to_owned(),
            import: Some("B".to_owned()),
            body: 0,
        };
        assert_eq!(source.text(), "import B\ndef x := 1");
    }

    #[test]
    fn the_lakefile_gets_an_option() {
        let toml = b"name = \"p\"\n\n[leanOptions]\nautoImplicit = false\n";
        let edited = edit_lakefile(Path::new("lakefile.toml"), toml);
        assert_eq!(
            String::from_utf8(edited).unwrap(),
            "name = \"p\"\n\n[leanOptions]\nmaxHeartbeats = 400000\nautoImplicit = false\n"
        );
        let edited = edit_lakefile(Path::new("lakefile.toml"), b"name = \"p\"\n");
        assert!(
            String::from_utf8(edited)
                .unwrap()
                .ends_with("[leanOptions]\nmaxHeartbeats = 400000\n")
        );
    }

    /// A project with `lakefile.toml` and the sources `A` and `B`, which
    /// imports `A`.
    pub(super) fn small_project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::write(root.join("lakefile.toml"), "name = \"p\"\n").unwrap();
        fs::write(root.join("lean-toolchain"), "leanprover/lean4:v4.37.0\n").unwrap();
        fs::write(root.join("A.lean"), "def a := 1\n").unwrap();
        fs::write(root.join("B.lean"), "import A\ndef b := a\n").unwrap();
        (dir, root)
    }

    #[test]
    fn each_kind_of_change_is_undone_by_the_next() {
        let (_dir, root) = small_project();
        let lakefile = root.join("lakefile.toml");
        let read = |path: &Path| fs::read_to_string(path).unwrap();
        let original = read(&lakefile);
        let mut rng = Rng(3);
        {
            let mut project = Project::open(&root, &[], None).unwrap();
            assert_eq!(
                project.possible(),
                Event::ALL
                    .into_iter()
                    .filter(|event| *event != Event::Toolchain)
                    .collect::<Vec<_>>()
            );
            let state = project.state();

            // The option and the comment of the lakefile are apart.
            project.change(Event::Options, &mut rng).unwrap().unwrap();
            assert!(read(&lakefile).contains("maxHeartbeats = 400000"));
            project.change(Event::Lakefile, &mut rng).unwrap().unwrap();
            assert!(read(&lakefile).contains("maxHeartbeats = 400000"));
            assert!(read(&lakefile).ends_with(LAKEFILE_COMMENT_TOML));
            project.change(Event::Options, &mut rng).unwrap().unwrap();
            assert_eq!(
                read(&lakefile),
                format!("{original}{LAKEFILE_COMMENT_TOML}")
            );
            project.change(Event::Lakefile, &mut rng).unwrap().unwrap();
            assert_eq!(read(&lakefile), original);
            assert_eq!(project.state(), state);

            // A removed source keeps its text for the requests, and no
            // other change brings it back.
            let text = project.change(Event::Remove, &mut rng).unwrap().unwrap();
            let file = PathBuf::from(text.strip_prefix("remove ").unwrap());
            assert!(!root.join(&file).exists());
            assert_eq!(
                project.text_of(&file).unwrap(),
                project.sources[&module_name(&file)].original
            );
            assert_ne!(project.state(), state);
            for _ in 0..20 {
                project.change(Event::Body, &mut rng).unwrap().unwrap();
                project.change(Event::Touch, &mut rng).unwrap().unwrap();
            }
            assert!(!root.join(&file).exists());
            let text = project.change(Event::Remove, &mut rng).unwrap().unwrap();
            assert_eq!(text, format!("restore {}", file.display()));
            assert!(root.join(&file).exists());

            // A touch changes the state, so the replay asks Lake again.
            let before = project.state();
            project.change(Event::Touch, &mut rng).unwrap().unwrap();
            assert_ne!(project.state(), before);

            project.change(Event::Remove, &mut rng).unwrap().unwrap();
            project.change(Event::Options, &mut rng).unwrap().unwrap();
        }
        // The drop puts all files back.
        assert_eq!(read(&lakefile), original);
        assert_eq!(read(&root.join("A.lean")), "def a := 1\n");
        assert_eq!(read(&root.join("B.lean")), "import A\ndef b := a\n");
    }

    #[test]
    fn a_lean_lakefile_has_no_option_change() {
        let (_dir, root) = small_project();
        fs::remove_file(root.join("lakefile.toml")).unwrap();
        fs::write(root.join("lakefile.lean"), "import Lake\n").unwrap();
        let mut project = Project::open(&root, &[], Some("other".to_owned())).unwrap();
        assert!(!project.possible().contains(&Event::Options));
        assert!(project.possible().contains(&Event::Toolchain));
        let mut rng = Rng(1);
        assert_eq!(project.change(Event::Options, &mut rng).unwrap(), None);
        project.change(Event::Lakefile, &mut rng).unwrap().unwrap();
        assert!(
            fs::read_to_string(root.join("lakefile.lean"))
                .unwrap()
                .ends_with(LAKEFILE_COMMENT_LEAN)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rebuild_removes_the_trace_and_runs_lake_build() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, root) = small_project();
        let lib = root.join(".lake/build/lib/lean");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("A.trace"), "{}").unwrap();
        fs::write(lib.join("B.trace"), "{}").unwrap();
        let lake = root.join("fake-lake");
        fs::write(&lake, "#!/bin/sh\necho \"$@\" >> lake.log\nexit 1\n").unwrap();
        fs::set_permissions(&lake, fs::Permissions::from_mode(0o755)).unwrap();
        let mut project = Project::open(&root, &[], None).unwrap();
        let state = project.state();
        let text = project.rebuild(&lake, &mut Rng(5)).unwrap().unwrap();
        let module = text.split(' ').nth(1).unwrap();
        assert!(text.ends_with("(exit 1)"), "{text}");
        assert!(!lib.join(format!("{module}.trace")).exists());
        assert_eq!(
            fs::read_to_string(root.join("lake.log")).unwrap(),
            format!("build {module}\n")
        );
        assert_ne!(project.state(), state);
    }

    #[test]
    fn too_few_changes_fail_the_check() {
        let mut events = BTreeMap::from([("touch", 5), ("body", 5)]);
        assert!(check_changes(&events, 100).is_ok());
        assert!(check_changes(&events, 101).is_err());
        events.insert("remove", 0);
        let error = check_changes(&events, 10).unwrap_err().to_string();
        assert_eq!(error, "no change of the kinds remove");
    }

    #[test]
    fn the_seed_gives_the_same_numbers() {
        let mut a = Rng(7);
        let mut b = Rng(7);
        let first: Vec<usize> = (0..5).map(|_| a.below(100)).collect();
        let second: Vec<usize> = (0..5).map(|_| b.below(100)).collect();
        assert_eq!(first, second);
        assert_eq!(a.below(0), 0);
    }

    fn call(max_rss: u64, cpu: u64) -> Run {
        Run {
            wall: Duration::from_millis(cpu),
            cpu: Some(Duration::from_millis(cpu)),
            max_rss: Some(max_rss << 20),
            code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn a_large_zan_dev_does_not_hide_the_answers_from_the_record() {
        // An answer from the record: a few milliseconds, and the peak of
        // zan-dev itself as the peak of the child.
        assert!(!ran_lake(&call(12, 4), Some(10 << 20)));
        assert!(!ran_lake(&call(300, 4), Some(300 << 20)));
        // A run of Lake.
        assert!(ran_lake(&call(250, 900), Some(10 << 20)));
        assert!(ran_lake(&call(300, 900), Some(300 << 20)));
        assert!(!ran_lake(&call(250, 4), None));
    }

    #[test]
    fn seals_see_each_change_of_an_answer() {
        let answer = |code, stdout: &[u8]| Answer {
            code,
            stdout: stdout.to_vec(),
        };
        let seal = answer(Some(0), b"{\"a\":1}").seal();
        assert_eq!(seal, answer(Some(0), b"{\"a\":1}").seal());
        assert_ne!(seal, answer(Some(0), b"{\"a\":2}").seal());
        assert_ne!(seal, answer(Some(1), b"{\"a\":1}").seal());
        assert_ne!(seal, answer(None, b"{\"a\":1}").seal());
        assert_ne!(seal, answer(Some(0), b"{\"a\":1}\n").seal());
    }

    #[test]
    fn module_names_come_from_paths() {
        assert_eq!(module_name(Path::new("A/B/C.lean")), "A.B.C");
        assert_eq!(module_name(Path::new("./Main.lean")), "Main");
        assert!(is_core("Std.Data.HashMap"));
        assert!(!is_core("Mathlib.Tactic"));
    }
}
