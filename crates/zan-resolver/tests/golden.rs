//! The resolver against real `lake update` runs.
//!
//! Each file in `tests/golden/<version>/` records one run of `lake update`
//! of that Lake version on local Git repositories: the repositories, the
//! Reservoir answers, the workspace before the run, and what Lake printed
//! and wrote. `tests/golden/gen.sh` and `tests/golden/run.py` make the
//! files. The test gives the same inputs to the resolver through a
//! [`Source`] that answers from the record, and checks that the resolver
//! ends as Lake did: the same exit, the same manifest text, the same new
//! toolchain, the same messages and the same checkouts.
//!
//! Lake prints messages of the Git layer (`cloning`, `fetching revision`,
//! `checking out revision`, the `stderr` of Git) and of the restart through
//! Elan. The resolver does not make these messages, so the test drops
//! them.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item, TableLike};
use zan_imports::Name;
use zan_manifest::PackageEntry;
use zan_reservoir::{GitSource, Package, Version};
use zan_resolver::solve::{Options, solve};
use zan_resolver::{
    ConfigLang, Event, ExistingClone, Input, InputVer, Level, Location, Outcome, Ref, Refs,
    Require, RequireSource, Root, Source, SourceError, Step, UpdateEpoch, resolve,
};
use zan_version::lake::ToolchainVer;

/// The Lake messages that the resolver does not make.
const GIT_MESSAGES: &[&str] = &[
    ": materializing new dependency",
    ": fetching revision '",
    ": checking out revision '",
    ": cloning ",
    ": URL has changed",
    ": remote URL changed",
    ": updating repository",
    "repository has local changes",
    "stderr:",
    "no Elan detected",
    "cannot auto-restart",
    "restarting Lake via Elan",
];

/// One recorded run.
#[derive(Debug)]
struct Golden {
    path: PathBuf,
    data: Value,
}

impl Golden {
    fn str(&self, keys: &[&str]) -> Option<&str> {
        let mut v = &self.data;
        for key in keys {
            v = v.get(key)?;
        }
        v.as_str()
    }
}

/// A [`Source`] that answers from a record.
#[derive(Debug)]
struct Recorded<'a> {
    repos: &'a serde_json::Map<String, Value>,
    reservoir: Option<&'a serde_json::Map<String, Value>>,
    files: &'a serde_json::Map<String, Value>,
    clone_dirs: Vec<String>,
}

fn source_error(message: impl Into<String>) -> SourceError {
    SourceError::new(zan_errors::Code::LakefileInvalid, message)
}

impl Recorded<'_> {
    fn repo(&self, url: &str) -> Result<&Value, SourceError> {
        self.repos
            .get(url)
            .ok_or_else(|| source_error(format!("no repository at {url}")))
    }

    fn commit_files(&self, url: &str, commit: &str) -> Option<&serde_json::Map<String, Value>> {
        self.repos
            .get(url)?
            .get("commits")?
            .get(commit)?
            .as_object()
    }

    fn file(&self, at: &Location) -> Option<String> {
        let (files, path) = match at {
            Location::Workspace(path) => (self.files, path),
            Location::Git { url, commit, path } => (self.commit_files(url, commit)?, path),
        };
        files.get(path)?.as_str().map(str::to_owned)
    }
}

/// Whether `files` has the file or the directory `path`.
fn has_path(files: &serde_json::Map<String, Value>, path: &str) -> bool {
    path == "."
        || files.contains_key(path)
        || files.keys().any(|f| {
            f.strip_prefix(path)
                .is_some_and(|rest| rest.starts_with('/'))
        })
}

impl Source for Recorded<'_> {
    fn refs(&mut self, url: &str) -> Result<Refs, SourceError> {
        let repo = self.repo(url)?;
        let refs = repo["refs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| Ref {
                name: r["name"].as_str().unwrap_or_default().to_owned(),
                oid: r["oid"].as_str().unwrap_or_default().to_owned(),
                peeled: r["peeled"].as_str().map(str::to_owned),
            })
            .collect();
        Ok(Refs {
            head: repo["head"].as_str().map(str::to_owned),
            refs,
        })
    }

    fn commit(&mut self, url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        if self.commit_files(url, oid).is_some() {
            return Ok(Some(oid.to_owned()));
        }
        let refs = self.refs(url)?;
        Ok(refs
            .refs
            .iter()
            .find(|r| r.oid == oid)
            .and_then(|r| r.peeled.clone()))
    }

    fn short_commit(&mut self, url: &str, rev: &str) -> Result<Option<String>, SourceError> {
        if rev.len() < 4 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let Some(commits) = self.repo(url)?["commits"].as_object() else {
            return Ok(None);
        };
        let mut found = commits.keys().filter(|c| c.starts_with(rev));
        match (found.next(), found.next()) {
            (Some(commit), None) => Ok(Some(commit.clone())),
            _ => Ok(None),
        }
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        Ok(self.file(at).map(String::into_bytes))
    }

    fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
        Ok(match at {
            Location::Workspace(path) => {
                has_path(self.files, path)
                    || self
                        .clone_dirs
                        .iter()
                        .any(|d| d == path || d.starts_with(&format!("{path}/")))
            }
            Location::Git { url, commit, path } => self
                .commit_files(url, commit)
                .is_some_and(|files| has_path(files, path)),
        })
    }

    fn requires(
        &mut self,
        _name: &Name,
        at: &Location,
        lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        if lang == ConfigLang::Lean {
            return Err(source_error("the test reads only `lakefile.toml`"));
        }
        let text = self
            .file(at)
            .ok_or_else(|| source_error(format!("no file at {at:?}")))?;
        let doc = text
            .parse::<DocumentMut>()
            .map_err(|e| source_error(e.to_string()))?;
        toml_requires(&doc).map_err(source_error)
    }

    fn reservoir_package(
        &mut self,
        scope: &str,
        name: &str,
    ) -> Result<Option<Package>, SourceError> {
        let Some(data) = self
            .reservoir
            .and_then(|r| r.get(&format!("{scope}/{name}")))
            .map(|v| &v["data"])
        else {
            return Ok(None);
        };
        let git = data["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["gitUrl"].is_string())
            .map(|s| GitSource {
                url: s["gitUrl"].as_str().unwrap_or_default().to_owned(),
                github_url: s["repoUrl"].as_str().map(str::to_owned),
                default_branch: s["defaultBranch"].as_str().map(str::to_owned),
                sub_dir: s["subDir"].as_str().map(str::to_owned),
            });
        Ok(Some(Package {
            name: data["name"].as_str().unwrap_or_default().to_owned(),
            full_name: data["fullName"].as_str().unwrap_or_default().to_owned(),
            git,
        }))
    }

    fn reservoir_versions(&mut self, scope: &str, name: &str) -> Result<Vec<Version>, SourceError> {
        let list = self
            .reservoir
            .and_then(|r| r.get(&format!("{scope}/{name}/versions")))
            .and_then(|v| v["data"].as_array())
            .ok_or_else(|| source_error(format!("no versions of {scope}/{name}")))?;
        Ok(list
            .iter()
            .map(|v| Version {
                version: v["version"].as_str().unwrap_or_default().to_owned(),
                revision: v["revision"].as_str().unwrap_or_default().to_owned(),
                tag: v["tag"].as_str().map(str::to_owned),
                toolchain: v["toolchain"].as_str().map(str::to_owned),
                date: v["date"].as_str().map(str::to_owned),
            })
            .collect())
    }
}

/// Lake's `stringToLegalOrSimpleName`.
fn legal_or_simple_name(text: &str) -> Name {
    let name = Name::parse(text);
    if !name.is_anonymous() && name.to_string() == text {
        name
    } else {
        Name::from_strs([text])
    }
}

fn get_str(t: &dyn TableLike, key: &str) -> Option<String> {
    t.get(key).and_then(Item::as_str).map(str::to_owned)
}

fn get_bool(t: &dyn TableLike, key: &str) -> bool {
    t.get(key).and_then(Item::as_bool).unwrap_or(false)
}

/// The `[[require]]` tables of a `lakefile.toml`, as
/// `Dependency.decodeToml` reads them.
fn toml_requires(doc: &DocumentMut) -> Result<Vec<Require>, String> {
    let Some(item) = doc.get("require") else {
        return Ok(Vec::new());
    };
    let tables = item
        .as_array_of_tables()
        .ok_or("require: expected an array of tables")?;
    let mut out = Vec::new();
    for t in tables {
        let name = get_str(t, "name").ok_or("require: missing name")?;
        let rev = get_str(t, "rev");
        let source = if let Some(dir) = get_str(t, "path") {
            Some(RequireSource::Path {
                dir,
                copy: get_bool(t, "copy"),
            })
        } else if let Some(git) = t.get("git") {
            let url = match git.as_str() {
                Some(url) => url.to_owned(),
                None => git
                    .as_table_like()
                    .and_then(|g| get_str(g, "url"))
                    .ok_or("require: git: expected a string or a table")?,
            };
            Some(RequireSource::Git {
                url,
                rev: rev.clone(),
                sub_dir: get_str(t, "subDir"),
            })
        } else if let Some(src) = t.get("source").and_then(Item::as_table_like) {
            match get_str(src, "type").as_deref() {
                Some("path") => Some(RequireSource::Path {
                    dir: get_str(src, "dir").unwrap_or_default(),
                    copy: get_bool(src, "copy"),
                }),
                Some("git") => Some(RequireSource::Git {
                    url: get_str(src, "url").unwrap_or_default(),
                    rev: get_str(src, "rev"),
                    sub_dir: get_str(src, "subDir"),
                }),
                _ => return Err("require: source: expected one of 'path' or 'git'".to_owned()),
            }
        } else {
            None
        };
        let version = if let Some(text) = get_str(t, "version") {
            InputVer::parse(&text)
                .map_err(|e| format!("invalid dependency version constraint: {e}"))?
        } else if let Some(rev) = rev {
            InputVer::Git(rev)
        } else {
            InputVer::None
        };
        out.push(Require {
            name: legal_or_simple_name(&name),
            scope: get_str(t, "scope").unwrap_or_default(),
            version,
            source,
        });
    }
    Ok(out)
}

/// The input of the run: the root lakefile, the arguments, the URL map
/// and the clones that were there before.
fn input(golden: &Golden) -> Input {
    let files = golden.data["root"]["files"]
        .as_object()
        .expect("root files");
    let text = files["lakefile.toml"].as_str().expect("root lakefile");
    let doc = text.parse::<DocumentMut>().expect("root lakefile is TOML");
    let mut root = Root::new(legal_or_simple_name(
        doc.get("name").and_then(Item::as_str).expect("root name"),
    ));
    root.requires = toml_requires(&doc).expect("root requires");
    if let Some(dir) = doc.get("packagesDir").and_then(Item::as_str) {
        dir.clone_into(&mut root.packages_dir);
    }
    if let Some(dir) = doc.get("lakeDir").and_then(Item::as_str) {
        dir.clone_into(&mut root.lake_dir);
    }
    root.fixed_toolchain = doc
        .get("fixedToolchain")
        .and_then(Item::as_bool)
        .unwrap_or(false);

    let args: Vec<&str> = golden.data["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let to_update = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .map(|a| Name::parse(a))
        .collect();
    let update_toolchain = !args.contains(&"--keep-toolchain");

    let mut url_map = BTreeMap::new();
    if let Some(map) = golden.str(&["env", "LAKE_PKG_URL_MAP"]) {
        let map: serde_json::Map<String, Value> =
            serde_json::from_str(map).expect("LAKE_PKG_URL_MAP is a JSON object");
        for (name, url) in map {
            let name = Name::from_json_str(&name).expect("a name");
            url_map.insert(name, url.as_str().expect("a URL").to_owned());
        }
    }

    // The URL of a clone is the URL of its entry in the old manifest.
    let old = files
        .get("lake-manifest.json")
        .and_then(Value::as_str)
        .and_then(|text| zan_manifest::parse(text.as_bytes()).ok());
    let mut clones = BTreeMap::new();
    for (name, commit) in golden.data["root"]["clones"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let url = old
            .iter()
            .flat_map(|m| &m.packages)
            .find(|e| e.name.to_string_unescaped() == *name)
            .and_then(|e| match &e.source {
                zan_manifest::Source::Git { url, .. } => Some(url.clone()),
                zan_manifest::Source::Path { .. } => None,
            })
            .unwrap_or_default();
        clones.insert(
            format!("{}/{name}", root.packages_dir),
            ExistingClone {
                url,
                commit: commit.as_str().map(str::to_owned),
            },
        );
    }
    Input {
        root,
        to_update,
        keep_pins: false,
        update_toolchain,
        url_map,
        clones,
    }
}

/// The messages of Lake, without the messages of the Git layer, with
/// workspace paths relative to the workspace.
fn lake_messages(golden: &Golden) -> Vec<String> {
    let stderr = golden.str(&["result", "stderr"]).unwrap_or_default();
    let work = format!("{}/root/", golden.str(&["work"]).expect("work"));
    let mut messages: Vec<String> = Vec::new();
    for line in stderr.lines() {
        let starts = ["info: ", "warning: ", "error: "]
            .iter()
            .any(|p| line.starts_with(p));
        match messages.last_mut() {
            Some(last) if !starts => {
                last.push('\n');
                last.push_str(line);
            }
            _ => messages.push(line.to_owned()),
        }
    }
    messages
        .into_iter()
        .filter(|m| !GIT_MESSAGES.iter().any(|g| m.contains(g)))
        .map(|m| {
            // Lake of Lean v4.32 knows manifest version 1.2.0 only.
            m.replace(&work, "")
                .replace("this Lake's '1.2.0'", "this Lake's '1.3.0'")
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn our_messages(events: &[Event], error: Option<&zan_resolver::Error>) -> Vec<String> {
    let mut out: Vec<String> = events
        .iter()
        .filter(|e| e.from_lake())
        .map(|e| {
            let level = match e.level() {
                Level::Info => "info",
                Level::Warning => "warning",
                Level::Note => "note",
            };
            format!("{level}: {e}").trim_end().to_owned()
        })
        .collect();
    if let Some(e) = error {
        out.push(format!("error: {e}").trim_end().to_owned());
    }
    out
}

/// Check the last checkout of each clone against the clones that Lake
/// left.
fn check_clones(golden: &Golden, input: &Input, steps: &[Step], problems: &mut Vec<String>) {
    let mut last = BTreeMap::new();
    for step in steps {
        if let Step::Checkout { dir, commit, .. } = step {
            last.insert(dir.clone(), commit.clone());
        }
    }
    // `run.py` only lists the clones in `.lake/packages`.
    if input.root.packages_dir != ".lake/packages" {
        return;
    }
    let left = golden.data["result"]["clones"].as_object();
    let prefix = ".lake/packages/";
    for (dir, commit) in &last {
        let Some(name) = dir.strip_prefix(prefix) else {
            continue;
        };
        let lake = left.and_then(|l| l.get(name)).and_then(Value::as_str);
        if lake != Some(commit.as_str()) {
            problems.push(format!(
                "clone {dir}: we check out {commit}, Lake has {lake:?}"
            ));
        }
    }
}

fn epoch(golden: &Golden) -> UpdateEpoch {
    let lake = golden.str(&["lake"]).expect("lake");
    UpdateEpoch::of_toolchain(&ToolchainVer::parse(&format!("v{lake}")))
        .expect("a Lake version that the resolver knows")
}

static EMPTY: LazyLock<serde_json::Map<String, Value>> = LazyLock::new(serde_json::Map::new);

fn source<'a>(golden: &'a Golden, input: &Input) -> Recorded<'a> {
    Recorded {
        repos: golden.data["repos"].as_object().unwrap_or(&EMPTY),
        reservoir: golden.data["reservoir"].as_object(),
        files: golden.data["root"]["files"].as_object().unwrap_or(&EMPTY),
        clone_dirs: input.clones.keys().cloned().collect(),
    }
}

fn run(golden: &Golden) -> Vec<String> {
    let epoch = epoch(golden);
    let input = input(golden);
    let mut source = source(golden, &input);
    let mut events = Vec::new();
    let result = resolve(&input, epoch, &mut source, &mut events);

    let mut problems = Vec::new();
    let exit = golden.data["result"]["exit"].as_i64().expect("exit");
    let ours = match &result {
        Ok(Outcome::Done(_)) => 0,
        Ok(Outcome::Restart { .. }) => 4,
        Err(_) => 1,
    };
    if ours != exit {
        problems.push(format!("exit: ours {ours}, Lake {exit}"));
    }
    match &result {
        Ok(Outcome::Done(resolution)) if exit == 0 => {
            let manifest = golden.str(&["result", "manifest"]).unwrap_or_default();
            if resolution.text != manifest {
                problems.push(format!(
                    "manifest differs\n--- ours\n{}--- Lake\n{manifest}",
                    resolution.text
                ));
            }
            check_clones(golden, &input, &resolution.steps, &mut problems);
        }
        Ok(Outcome::Restart { toolchain, steps }) if exit == 4 => {
            let lake = golden.str(&["result", "toolchain"]).unwrap_or_default();
            if toolchain.to_string() != lake {
                problems.push(format!("toolchain: ours {toolchain}, Lake {lake}"));
            }
            check_clones(golden, &input, steps, &mut problems);
        }
        _ => {}
    }
    let ours = our_messages(&events, result.as_ref().err());
    let lake = lake_messages(golden);
    if ours != lake {
        let mut text = String::from("messages differ\n--- ours\n");
        for m in &ours {
            let _ = writeln!(text, "{m}");
        }
        text.push_str("--- Lake\n");
        for m in &lake {
            let _ = writeln!(text, "{m}");
        }
        problems.push(text);
    }
    problems
}

fn goldens() -> Vec<Golden> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut out = Vec::new();
    for version in fs::read_dir(&dir).expect("tests/golden") {
        let version = version.expect("entry").path();
        if !version.is_dir() {
            continue;
        }
        for file in fs::read_dir(&version).expect("version dir") {
            let path = file.expect("entry").path();
            if path.extension().is_some_and(|e| e == "json") {
                let text = fs::read_to_string(&path).expect("read golden");
                let data = serde_json::from_str(&text).expect("golden is JSON");
                out.push(Golden { path, data });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

#[test]
fn golden_runs_match_lake() {
    let goldens = goldens();
    assert!(goldens.len() >= 90, "only {} golden runs", goldens.len());
    let mut report = String::new();
    let mut failed = 0;
    for golden in &goldens {
        let problems = run(golden);
        if !problems.is_empty() {
            failed += 1;
            let _ = writeln!(report, "== {}", golden.path.display());
            for p in problems {
                let _ = writeln!(report, "{p}");
            }
        }
    }
    assert!(
        failed == 0,
        "{failed} of {} golden runs differ from Lake\n{report}",
        goldens.len()
    );
}

/// Two packages need different commits. Lake takes the first one.
const FIRST_WINS: &str = "conflict of commits";
/// Lake only gives a warning about the toolchains.
const LAKE_WARNS: &str = "conflict of toolchains";
/// The root requires a package two times, and Lake writes it two times.
const TWO_TIMES: &str = "duplicate";
/// The rules of the Lake before v4.37: the root does not always win with
/// `--keep-toolchain`, the default branch depends on the clone on the
/// disk, and an unknown name to update is not an error.
const OLD_RULES: &str = "old rules";
/// Both fail, but the text is not the same.
const BOTH_FAIL: &str = "text of the error";

/// The runs where the solver does not do what Lake does, and why.
const SOLVER_DIFFERS: &[(&str, &str)] = &[
    ("/diamond.json", FIRST_WINS),
    ("/diamond-swapped.json", FIRST_WINS),
    ("/toolchain-clash.json", LAKE_WARNS),
    ("/fixed-older.json", LAKE_WARNS),
    ("/duplicate.json", TWO_TIMES),
    ("v4.37.1/duplicate-keep.json", TWO_TIMES),
    ("v4.38.0-rc2/duplicate-keep.json", TWO_TIMES),
    ("v4.32.0/override-keep.json", OLD_RULES),
    ("v4.32.0/defaultbranch-main-only.json", OLD_RULES),
    ("v4.32.0/selective-unknown.json", OLD_RULES),
    ("v4.37.1/copy.json", BOTH_FAIL),
    ("v4.38.0-rc2/copy.json", BOTH_FAIL),
];

/// The solver gives the manifest, the toolchain or the error of Lake, but
/// for the documented differences.
#[test]
fn the_solver_agrees_with_lake() {
    let mut report = String::new();
    for golden in &goldens() {
        let (epoch, input) = (epoch(golden), input(golden));
        let mut source = source(golden, &input);
        let lake = resolve(&input, epoch, &mut source, &mut Vec::new());
        let ours = solve(&input, epoch, Options::default(), &mut source);
        let (lake, ours) = match (lake, ours) {
            (Ok(Outcome::Done(lake)), Ok(ours)) => (lake.text, ours.text),
            (Ok(Outcome::Restart { toolchain, .. }), Ok(ours)) => {
                let ours = ours.toolchain.map(|tc| tc.to_string());
                (toolchain.to_string(), ours.unwrap_or_default())
            }
            (Ok(_), Err(e)) => ("a result".to_owned(), e.to_string()),
            (Err(e), Ok(_)) => (e.to_string(), "a result".to_owned()),
            (Err(lake), Err(ours)) => (lake.to_string(), ours.to_string()),
        };
        let path = golden.path.to_string_lossy().replace('\\', "/");
        let known = SOLVER_DIFFERS.iter().any(|(end, _)| path.ends_with(end));
        if (lake != ours) != known {
            let _ = writeln!(report, "== {path}\n--- ours\n{ours}\n--- Lake\n{lake}");
        }
    }
    assert!(report.is_empty(), "{report}");
}

/// Run `lake update` a second time on the workspace that a golden run
/// left, with the same arguments. The second run must write the same
/// manifest and check out no new commit. `zan update` says "Already up to
/// date" from a full run that changes nothing, so this is the check that
/// a fast answer is the answer of a full run.
fn rerun(golden: &Golden) -> Vec<String> {
    let mut data = golden.data.clone();
    let result = data["result"].clone();
    data["root"]["files"]["lake-manifest.json"] = result["manifest"].clone();
    data["root"]["clones"] = result["clones"].clone();
    let again = Golden {
        path: golden.path.clone(),
        data,
    };
    let lake = again.str(&["lake"]).expect("lake");
    let epoch = UpdateEpoch::of_toolchain(&ToolchainVer::parse(&format!("v{lake}")))
        .expect("a Lake version that the resolver knows");
    let input = input(&again);
    let empty = serde_json::Map::new();
    let mut source = Recorded {
        repos: again.data["repos"].as_object().unwrap_or(&empty),
        reservoir: again.data["reservoir"].as_object(),
        files: again.data["root"]["files"].as_object().unwrap_or(&empty),
        clone_dirs: input.clones.keys().cloned().collect(),
    };
    let mut events = Vec::new();
    let mut problems = Vec::new();
    match resolve(&input, epoch, &mut source, &mut events) {
        Ok(Outcome::Done(resolution)) => {
            let manifest = result["manifest"].as_str().unwrap_or_default();
            if resolution.text != manifest {
                problems.push(format!(
                    "second run: manifest differs\n--- second\n{}--- first\n{manifest}",
                    resolution.text
                ));
            }
            if input.root.packages_dir == ".lake/packages" {
                for step in &resolution.steps {
                    let Step::Checkout { dir, commit, .. } = step else {
                        continue;
                    };
                    let had = input.clones.get(dir).and_then(|c| c.commit.as_deref());
                    if had != Some(commit.as_str()) {
                        problems.push(format!(
                            "second run: checks out {commit} in {dir}, which has {had:?}"
                        ));
                    }
                }
            }
        }
        Ok(Outcome::Restart { toolchain, .. }) => {
            problems.push(format!("second run: restarts with {toolchain}"));
        }
        Err(e) => problems.push(format!("second run: error: {e}")),
    }
    problems
}

/// The goldens where a second `lake update` does change the result.
/// Before v4.35, a fresh clone with no `rev` checks out the default
/// branch of the remote, but the update of a clone uses `master` (spec
/// 8.12.1 item 1). So the second run moves to `master`, or fails if the
/// remote has no `master`.
const SECOND_RUN_DIFFERS: [&str; 2] = [
    "v4.32.0/defaultbranch-both.json",
    "v4.32.0/defaultbranch-main-only.json",
];

#[test]
fn second_runs_change_nothing() {
    let mut report = String::new();
    let mut failed = 0;
    let mut runs = 0;
    for golden in &goldens() {
        if golden.data["result"]["exit"].as_i64() != Some(0) {
            continue;
        }
        runs += 1;
        let problems = rerun(golden);
        if SECOND_RUN_DIFFERS
            .iter()
            .any(|known| golden.path.ends_with(known))
        {
            // Lake differs here too. Check that the list is still true.
            assert!(
                !problems.is_empty(),
                "{} now gives the same second run",
                golden.path.display()
            );
            continue;
        }
        if !problems.is_empty() {
            failed += 1;
            let _ = writeln!(report, "== {}", golden.path.display());
            for p in problems {
                let _ = writeln!(report, "{p}");
            }
        }
    }
    assert!(runs >= 60, "only {runs} golden runs end with no error");
    assert!(
        failed == 0,
        "{failed} of {runs} second runs differ\n{report}"
    );
}

#[test]
fn toml_names() {
    assert_eq!(legal_or_simple_name("foo").to_string(), "foo");
    assert_eq!(
        legal_or_simple_name("my-pkg").to_string_unescaped(),
        "my-pkg"
    );
}

/// The commit hash and the URL of a package in [`solve_versions`].
fn sha(n: u32) -> String {
    format!("{n:040x}")
}

fn url(name: &str) -> String {
    format!("https://example.com/{name}")
}

/// Solve a project that requires a version of `a`. Each version of `a`,
/// newest first, has the packages and the commits of its manifest.
/// Commit 1 of `l` needs commit 1 of `m`. `m` has the commits 1 and 2, and
/// commit 9 is not there. The result has the chosen packages.
fn solve_versions(versions: &[&[(&str, u32)]]) -> Result<Vec<(String, String)>, String> {
    let package = |needs: &[(&str, u32)]| {
        let entries: Vec<Value> = needs
            .iter()
            .map(|(name, commit)| {
                json!({
                    "type": "git", "url": url(name), "rev": sha(*commit),
                    "inputRev": sha(*commit), "subDir": null, "name": name, "scope": "",
                    "inherited": false, "configFile": "lakefile.lean",
                    "manifestFile": "lake-manifest.json",
                })
            })
            .collect();
        let manifest = json!({
            "version": "1.1.0", "name": "p", "lakeDir": ".lake",
            "packagesDir": ".lake/packages", "packages": entries,
        });
        json!({ "lakefile.lean": "", "lake-manifest.json": manifest.to_string() })
    };
    let (mut commits, mut list) = (serde_json::Map::new(), Vec::new());
    for (n, needs) in (1..).zip(versions.iter().rev()) {
        commits.insert(sha(n), package(needs));
        list.push(json!({
            "version": format!("1.{n}.0"), "revision": sha(n), "date": format!("202{n}-01-01"),
        }));
    }
    let golden = Golden {
        path: PathBuf::new(),
        data: json!({
            "lake": "4.38.0-rc2",
            "root": { "files": { "lakefile.toml":
                "name = \"root\"\n[[require]]\nname = \"a\"\nscope = \"t\"\nversion = \"^1.0\"\n"
            } },
            "repos": {
                url("a"): { "refs": [], "commits": commits },
                url("l"): { "refs": [], "commits": { sha(1): package(&[("m", 1)]) } },
                url("m"): { "refs": [], "commits": { sha(1): package(&[]), sha(2): package(&[]) } },
            },
            "reservoir": {
                "t/a": { "data":
                    { "name": "a", "fullName": "t/a", "sources": [{ "gitUrl": url("a") }] } },
                "t/a/versions": { "data": list },
            },
        }),
    };
    let input = input(&golden);
    let options = Options::default();
    let solution = solve(
        &input,
        epoch(&golden),
        options,
        &mut source(&golden, &input),
    );
    let picks = solution.map_err(|e| e.to_string())?.manifest.packages;
    let commit = |e: PackageEntry| match e.source {
        zan_manifest::Source::Git { rev, .. } => (e.name.to_string(), rev),
        zan_manifest::Source::Path { dir, .. } => (e.name.to_string(), dir),
    };
    Ok(picks.into_iter().map(commit).collect())
}

/// A version that the solver does not choose has no effect on the commits
/// of the other packages. The first case is from a random problem (seed
/// 3904 of the comparison with a brute-force search).
#[test]
fn a_version_that_is_not_chosen_does_not_count() {
    let expect = |a| {
        Ok(vec![
            ("a".to_owned(), sha(a)),
            ("l".to_owned(), sha(1)),
            ("m".to_owned(), sha(1)),
        ])
    };
    // The older version needs a commit that is not there.
    assert_eq!(solve_versions(&[&[("l", 1)], &[("m", 9)]]), expect(2));
    // The same for the newer version, so the solver must read both.
    assert_eq!(solve_versions(&[&[("m", 9)], &[("l", 1)]]), expect(1));
    // Lake takes `m` from `l`, not from the version that does not fit.
    let newer: &[_] = &[("l", 9), ("m", 2)];
    assert_eq!(solve_versions(&[newer, &[("l", 1)]]), expect(1));
}
