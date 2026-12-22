//! The solver on packages of Reservoir.
//!
//! `tests/reservoir/conflicts.json` has five projects from the Reservoir
//! index whose requirements do not agree, with the index entries of their
//! dependencies. The test checks the whole text of each conflict.
//!
//! The ignored test compares the solver with `lake update` on all the
//! projects of an index. The index is a directory with
//! `OWNER/NAME/versions.json`:
//!
//! ```text
//! ZAN_RESERVOIR_INDEX=DIR cargo test -p zan-resolver --test solve_reservoir -- --ignored --nocapture
//! ```
//!
//! An optional `DIR/commits.json` is a list of entries for commits that the
//! index does not have.
//!
//! The index has manifests, but no lakefiles and no refs. So the test
//! takes the `inputRev` of a project as a ref for the commit in its
//! manifest. It only shows if the metadata of the packages agree, and not
//! if the packages compile.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs};

use serde_json::Value;
use zan_imports::Name;
use zan_manifest::{Format, Manifest, PackageEntry};
use zan_reservoir::{Package, Version};
use zan_resolver::solve::{Notice, Options, SolveError, solve};
use zan_resolver::{
    ConfigLang, Event, Input, InputVer, Location, Outcome, Ref, Refs, Require, RequireSource, Root,
    Source, SourceError, UpdateEpoch, resolve,
};
use zan_version::lake::ToolchainVer;

/// The entries of an index, by commit.
#[derive(Debug, Default)]
struct Index {
    commits: HashMap<String, Value>,
    /// The tags of each repository, from the index and from `inputRev`s.
    refs: HashMap<String, BTreeMap<String, String>>,
}

fn str<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn deps(version: &Value) -> impl Iterator<Item = &Value> {
    version["dependencies"].as_array().into_iter().flatten()
}

fn is_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether a ref that is only known from a manifest looks like a tag.
fn is_tag(rev: &str) -> bool {
    let rev = rev.strip_prefix('v').unwrap_or(rev);
    rev.contains('.') && rev.starts_with(|c: char| c.is_ascii_digit())
}

/// One name for each repository. GitHub sends the old URL of lean4-cli to
/// the new one.
fn repository(url: &str) -> String {
    let url = url.trim_end_matches(".git").to_ascii_lowercase();
    url.replace("/mhuisi/lean4-cli", "/leanprover/lean4-cli")
}

impl Index {
    fn add(&mut self, versions: Vec<Value>) {
        for v in versions {
            if let (Some(url), Some(tag)) = (v["url"].as_str(), v["tag"].as_str()) {
                let refs = self.refs.entry(repository(url)).or_default();
                refs.insert(tag.to_owned(), str(&v, "revision").to_owned());
            }
            for dep in deps(&v) {
                let (input, rev) = (str(dep, "inputRev"), str(dep, "rev"));
                if !input.is_empty() && !is_sha(input) {
                    let refs = self.refs.entry(repository(str(dep, "url"))).or_default();
                    refs.entry(input.to_owned())
                        .or_insert_with(|| rev.to_owned());
                }
            }
            self.commits.insert(str(&v, "revision").to_owned(), v);
        }
    }
}

/// The requires of a lakefile, from the manifest next to it.
fn requires(version: &Value) -> Vec<Require> {
    let own = deps(version).filter(|d| d["transitive"] != true && d["type"] == "git");
    let require = |d: &Value| {
        let rev = d["inputRev"].as_str().map(str::to_owned);
        Require {
            name: Name::from_strs([str(d, "name")]),
            scope: str(d, "scope").to_owned(),
            version: rev.clone().map_or(InputVer::None, InputVer::Git),
            source: Some(RequireSource::Git {
                url: str(d, "url").to_owned(),
                rev,
                sub_dir: None,
            }),
        }
    };
    // A manifest has the last require first.
    let mut all: Vec<Require> = own.map(require).collect();
    all.reverse();
    all
}

/// A project: a version in the index, as the root of a workspace.
struct Project<'a> {
    index: &'a Index,
    root: &'a Value,
}

impl Project<'_> {
    fn version(&self, at: &Location) -> Option<&Value> {
        match at {
            Location::Workspace(_) => Some(self.root),
            Location::Git { commit, .. } => self.index.commits.get(commit),
        }
    }

    fn input(&self) -> Input {
        let mut root = Root::new(Name::from_strs(["project"]));
        root.requires = requires(self.root);
        Input {
            root,
            to_update: Vec::new(),
            keep_pins: false,
            update_toolchain: true,
            url_map: BTreeMap::new(),
            clones: BTreeMap::new(),
        }
    }
}

fn manifest(version: &Value) -> String {
    let format = Format::of_toolchain("leanprover/lean4:v4.38.0").unwrap();
    let packages = deps(version)
        .filter(|d| d["type"] == "git")
        .map(|d| PackageEntry {
            name: Name::from_strs([str(d, "name")]),
            scope: str(d, "scope").to_owned(),
            inherited: d["transitive"] == true,
            config_file: "lakefile".to_owned(),
            manifest_file: None,
            source: zan_manifest::Source::Git {
                url: str(d, "url").to_owned(),
                rev: str(d, "rev").to_owned(),
                input_rev: d["inputRev"].as_str().map(str::to_owned),
                sub_dir: None,
            },
        });
    let manifest = Manifest {
        version: format.version(),
        name: Name::from_strs(["package"]),
        lake_dir: ".lake".to_owned(),
        packages_dir: Some(".lake/packages".to_owned()),
        fixed_toolchain: false,
        packages: packages.collect(),
    };
    manifest.to_text(format)
}

impl Source for Project<'_> {
    fn refs(&mut self, url: &str) -> Result<Refs, SourceError> {
        let mut all = self
            .index
            .refs
            .get(&repository(url))
            .cloned()
            .unwrap_or_default();
        for d in deps(self.root).filter(|d| repository(str(d, "url")) == repository(url)) {
            let rev = d["inputRev"].as_str().unwrap_or("master");
            all.insert(rev.to_owned(), str(d, "rev").to_owned());
        }
        let refs = all.into_iter().map(|(name, oid)| {
            let kind = if is_tag(&name) { "tags" } else { "heads" };
            let name = format!("refs/{kind}/{name}");
            Ref {
                name,
                oid,
                peeled: None,
            }
        });
        Ok(Refs {
            head: None,
            refs: refs.collect(),
        })
    }

    fn commit(&mut self, _: &str, oid: &str) -> Result<Option<String>, SourceError> {
        Ok(Some(oid.to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        let (Location::Workspace(path) | Location::Git { path, .. }) = at;
        let text = self.version(at).and_then(|v| match path.as_str() {
            "lean-toolchain" => v["toolchain"].as_str().map(str::to_owned),
            "lake-manifest.json" => v["dependencies"].is_array().then(|| manifest(v)),
            _ => None,
        });
        Ok(text.map(String::into_bytes))
    }

    fn exists(&mut self, _: &Location) -> Result<bool, SourceError> {
        Ok(true)
    }

    fn requires(
        &mut self,
        _: &Name,
        at: &Location,
        _: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        Ok(self.version(at).map_or_else(Vec::new, requires))
    }

    fn reservoir_package(&mut self, _: &str, _: &str) -> Result<Option<Package>, SourceError> {
        Ok(None)
    }

    fn reservoir_versions(&mut self, _: &str, _: &str) -> Result<Vec<Version>, SourceError> {
        Ok(Vec::new())
    }
}

fn epoch() -> UpdateEpoch {
    UpdateEpoch::of_toolchain(&ToolchainVer::parse("v4.38.0-rc2")).unwrap()
}

fn text(e: &SolveError) -> String {
    let d = e.to_diagnostic();
    let mut out = format!("error[{}]: {}\n", d.code(), d.message());
    for line in d.details() {
        let _ = writeln!(out, "  {line}");
    }
    for hint in d.hints() {
        let _ = writeln!(out, "hint: {hint}");
    }
    out
}

#[test]
fn conflicts_of_real_projects() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reservoir");
    let data = fs::read_to_string(dir.join("conflicts.json")).expect("conflicts.json");
    let data: Value = serde_json::from_str(&data).expect("JSON");
    let mut index = Index::default();
    index.add(data["versions"].as_array().expect("versions").clone());
    let mut ours = String::new();
    for (name, root) in data["projects"].as_object().expect("projects") {
        let root = &index.commits[root.as_str().expect("a commit")];
        let mut project = Project {
            index: &index,
            root,
        };
        let mut input = project.input();
        input.update_toolchain = data["keepToolchain"]
            .as_array()
            .is_none_or(|k| !k.iter().any(|k| k.as_str() == Some(name)));
        let e = solve(&input, epoch(), Options::default(), &mut project).expect_err("a conflict");
        let _ = writeln!(ours, "== {name}\n{}", text(&e));
    }
    let file = dir.join("conflicts.txt");
    if env::var_os("ZAN_UPDATE_SNAPSHOTS").is_some() {
        fs::write(&file, &ours).expect("write the snapshot");
    }
    let expect = fs::read_to_string(&file).expect("conflicts.txt");
    assert_eq!(ours, expect.replace("\r\n", "\n"));
}

/// The name, the commit and the toolchain that a manifest gives.
fn picks(manifest: &Manifest) -> BTreeSet<(String, String)> {
    let git = |e: &PackageEntry| match &e.source {
        zan_manifest::Source::Git { rev, .. } => rev.clone(),
        zan_manifest::Source::Path { dir, .. } => dir.clone(),
    };
    let all = manifest.packages.iter();
    all.map(|e| (e.name.to_string_unescaped(), git(e)))
        .collect()
}

/// Whether `zan update` warns that two dependencies pin a package at
/// different commits (Z0408), if the index has all direct dependencies, and
/// how the results of the two resolvers are different.
fn compare(project: &mut Project<'_>, update_toolchain: bool) -> [String; 3] {
    let mut input = project.input();
    input.update_toolchain = update_toolchain;
    let mut events = Vec::new();
    let mut run = |input: &Input| {
        events.clear();
        resolve(input, epoch(), project, &mut events)
    };
    let mut toolchain = None;
    let mut lake = run(&input);
    if let Ok(Outcome::Restart { toolchain: tc, .. }) = &lake {
        toolchain = Some(tc.clone());
        let mut keep = input.clone();
        keep.update_toolchain = false;
        lake = run(&keep);
    }
    let unknown = deps(project.root)
        .filter(|d| d["transitive"] != true)
        .any(|d| !project.index.commits.contains_key(str(d, "rev")));
    let known = if unknown {
        "a direct dependency is not in the index"
    } else {
        "all direct dependencies are in the index"
    };
    let ours = solve(&input, epoch(), Options::default(), project);
    let cause = match (lake, ours) {
        (Ok(Outcome::Done(lake)), Ok(ours)) => {
            let have = project.root["toolchain"].as_str().map(ToolchainVer::parse);
            let not_lakes = |n: &Notice| matches!(n, Notice::NotLakesChoice { .. });
            if picks(&lake.manifest) != picks(&ours.manifest) {
                if ours.notices.iter().any(not_lakes) {
                    "other commits: a tag of a direct dependency wins".to_owned()
                } else {
                    "OTHER COMMITS, no notice".to_owned()
                }
            } else if lake.text != ours.text {
                "SAME COMMITS, other text".to_owned()
            } else if ours.toolchain != toolchain.or(have) {
                "OTHER TOOLCHAIN".to_owned()
            } else {
                let unknown = |n: &Notice| matches!(n, Notice::RequirementsUnknown { .. });
                if ours.notices.iter().any(unknown) {
                    "same, but the requirements of a package are not known".to_owned()
                } else {
                    "same manifest and toolchain".to_owned()
                }
            }
        }
        (Ok(Outcome::Restart { .. }), Ok(_)) => "RESTART WITH NO UPDATE".to_owned(),
        (Ok(_), Err(SolveError::Conflict(c))) => {
            let hint = if c.fixes.is_empty() { "no fix" } else { "fix" };
            format!("conflict {} ({hint}), Lake goes on", c.code)
        }
        (Ok(_), Err(e)) => format!("READ ERROR {}", e.code()),
        (Err(e), Ok(_)) => format!("LAKE FAILS {}", e.code()),
        (Err(_), Err(_)) => "both fail".to_owned(),
    };
    let pins = |e: &Event| matches!(e, Event::PinConflict { .. });
    let pins = if events.iter().any(pins) {
        "Z0408"
    } else {
        "no Z0408"
    };
    [pins.to_owned(), known.to_owned(), cause]
}

#[test]
#[ignore = "needs a copy of the Reservoir index"]
#[allow(clippy::print_stdout)]
fn compare_with_lake_on_the_index() {
    let dir = env::var_os("ZAN_RESERVOIR_INDEX").expect("ZAN_RESERVOIR_INDEX");
    let mut index = Index::default();
    let mut newest = Vec::new();
    let list = |dir: &Path| -> BTreeSet<PathBuf> {
        let all = fs::read_dir(dir).into_iter().flatten().flatten();
        all.map(|e| e.path()).collect()
    };
    let dir = PathBuf::from(dir);
    for package in list(&dir).iter().flat_map(|owner| list(owner)) {
        let Ok(text) = fs::read_to_string(package.join("versions.json")) else {
            continue;
        };
        let mut data: Value = serde_json::from_str(&text).expect("JSON");
        if data.is_object() {
            data = data["data"].take();
        }
        let mut versions = data.as_array().cloned().unwrap_or_default();
        let about = fs::read_to_string(package.join("metadata.json")).unwrap_or_default();
        let about: Value = serde_json::from_str(&about).unwrap_or_default();
        for v in &mut versions {
            v["url"] = about["sources"][0]["gitUrl"].clone();
        }
        if let Some(v) = versions.first()
            && deps(v).next().is_some()
            && v["toolchain"].is_string()
        {
            let name = package.strip_prefix(&dir).expect("a path in the index");
            let name = name.to_string_lossy().replace('\\', "/");
            newest.push((name, str(v, "revision").to_owned()));
        }
        index.add(versions);
    }
    if let Ok(text) = fs::read_to_string(dir.join("commits.json")) {
        index.add(serde_json::from_str(&text).expect("JSON"));
    }
    for update in [true, false] {
        let mut counts: BTreeMap<[String; 3], Vec<&str>> = BTreeMap::new();
        for (name, revision) in &newest {
            let mut project = Project {
                index: &index,
                root: &index.commits[revision],
            };
            let key = compare(&mut project, update);
            counts.entry(key).or_default().push(name);
            if env::var("ZAN_SHOW").is_ok_and(|show| name.starts_with(&show)) {
                let mut input = project.input();
                input.update_toolchain = update;
                match solve(&input, epoch(), Options::default(), &mut project) {
                    Ok(s) => println!("{:#?}\n{}", s.notices, s.text),
                    Err(e) => println!("== {name}\n{}", text(&e)),
                }
            }
        }
        println!("update_toolchain = {update}: {} projects", newest.len());
        for ([pins, known, cause], names) in &counts {
            println!("{:5} {cause}; {known}; {pins}", names.len());
            if pins == "Z0408" || !cause.starts_with("same") {
                println!("      {}", names.join(" "));
            }
        }
    }
}
