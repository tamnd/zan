//! The solver on small workspaces: the text of each kind of conflict, a
//! comparison with a brute-force search, and the same answer for the same
//! input.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;

use zan_errors::Diagnostic;
use zan_imports::Name;
use zan_manifest::{Format, Manifest, PackageEntry};
use zan_reservoir::{GitSource, Package, Version};
use zan_resolver::solve::{Completed, Fix, Options, Origin, Solution, SolveError, complete, solve};
use zan_resolver::{
    ConfigLang, Input, InputVer, Location, Ref, Refs, Require, RequireSource, Root, Source,
    SourceError, Step, UpdateEpoch, origin,
};
use zan_version::lake::ToolchainVer;

/// Repositories, Reservoir answers and workspace files in memory.
#[derive(Debug, Clone, Default)]
struct World {
    refs: BTreeMap<String, Vec<Ref>>,
    files: BTreeMap<String, String>,
    lakefiles: BTreeMap<String, Vec<Require>>,
    versions: BTreeMap<String, Vec<Version>>,
    /// Use the Lake of Lean v4.32, which clones a repository where a later
    /// Lake fetches one revision.
    clones: bool,
    /// The remote does not answer for these commits.
    offline: BTreeSet<String>,
}

/// A dependency in a manifest: name, repository, commit, `inputRev` and
/// `inherited`.
type Dep<'a> = (&'a str, &'a str, u32, Option<&'a str>, bool);

fn sha(n: u32) -> String {
    format!("{n:07x}{n:033x}")
}

fn url(repo: &str) -> String {
    format!("https://example.com/{repo}")
}

fn at(repo: &str, commit: u32) -> String {
    format!("{}@{}/", url(repo), sha(commit))
}

fn name(text: &str) -> Name {
    Name::from_strs([text])
}

impl World {
    /// Add a commit with a `lakefile.lean` and a manifest.
    fn commit(&mut self, repo: &str, commit: u32, toolchain: &str, deps: &[Dep<'_>]) {
        self.manifest(repo, commit, toolchain, false, deps);
    }

    fn manifest(
        &mut self,
        repo: &str,
        commit: u32,
        toolchain: &str,
        fixed_toolchain: bool,
        deps: &[Dep<'_>],
    ) {
        let entry = |&(dep, repo, commit, input_rev, inherited): &Dep<'_>| PackageEntry {
            name: name(dep),
            scope: String::new(),
            inherited,
            config_file: "lakefile".to_owned(),
            manifest_file: Some("lake-manifest.json".to_owned()),
            source: zan_manifest::Source::Git {
                url: url(repo),
                rev: sha(commit),
                input_rev: input_rev.map(str::to_owned),
                sub_dir: None,
            },
        };
        let format = Format::of_toolchain("leanprover/lean4:v4.38.0").unwrap();
        let manifest = Manifest {
            version: format.version(),
            name: name(repo),
            lake_dir: ".lake".to_owned(),
            packages_dir: Some(".lake/packages".to_owned()),
            fixed_toolchain,
            packages: deps.iter().map(entry).collect(),
        };
        let at = at(repo, commit);
        self.files
            .insert(format!("{at}lakefile.lean"), String::new());
        self.files
            .insert(format!("{at}lake-manifest.json"), manifest.to_text(format));
        self.files
            .insert(format!("{at}lean-toolchain"), toolchain.to_owned());
    }

    /// Whether there is a file in the directory.
    fn has(&self, dir: &str) -> bool {
        let mut after = self.files.range(dir.to_owned()..);
        after.next().is_some_and(|(f, _)| f.starts_with(dir))
    }

    fn git_ref(&mut self, repo: &str, name: &str, commit: u32) {
        let refs = self.refs.entry(url(repo)).or_default();
        refs.retain(|r| r.name != name);
        refs.push(Ref {
            name: name.to_owned(),
            oid: sha(commit),
            peeled: None,
        });
    }

    fn tag(&mut self, repo: &str, tag: &str, commit: u32) {
        self.git_ref(repo, &format!("refs/tags/{tag}"), commit);
    }

    fn branch(&mut self, repo: &str, branch: &str, commit: u32) {
        self.git_ref(repo, &format!("refs/heads/{branch}"), commit);
    }

    /// Add a Reservoir version with a date in the year `year`.
    fn version(&mut self, repo: &str, version: &str, year: u32, commit: u32) {
        self.versions
            .entry(format!("t/{repo}"))
            .or_default()
            .push(Version {
                version: version.to_owned(),
                revision: sha(commit),
                tag: None,
                toolchain: None,
                date: Some(format!("{year}-01-01T00:00:00Z")),
            });
    }

    fn project_toolchain(&mut self, toolchain: &str) {
        self.files
            .insert("lean-toolchain".to_owned(), toolchain.to_owned());
    }

    fn solve(&self, input: &Input) -> Result<Solution, SolveError> {
        self.solve_with(input, Options::default())
    }

    fn epoch(&self) -> UpdateEpoch {
        let lake = if self.clones {
            "v4.32.0"
        } else {
            "v4.38.0-rc2"
        };
        UpdateEpoch::of_toolchain(&ToolchainVer::parse(lake)).unwrap()
    }

    fn solve_with(&self, input: &Input, options: Options) -> Result<Solution, SolveError> {
        solve(input, self.epoch(), options, &mut self.clone())
    }

    /// The steps for a solution, with the lakefiles of the packages.
    fn complete(&self, input: &Input, solution: &Solution) -> Completed {
        let (epoch, mut events) = (self.epoch(), Vec::new());
        complete(input, epoch, solution, &mut self.clone(), &mut events).unwrap()
    }

    /// The error as a person sees it.
    fn conflict(&self, input: &Input) -> String {
        text(&self.solve(input).expect_err("a conflict"))
    }
}

fn text(e: &SolveError) -> String {
    diagnostic(&e.to_diagnostic())
}

fn diagnostic(d: &Diagnostic) -> String {
    use std::fmt::Write as _;
    let mut out = format!("{}[{}]: {}\n", d.code().level(), d.code(), d.message());
    for line in d.details() {
        let _ = writeln!(out, "  {line}");
    }
    for cause in d.causes() {
        let _ = writeln!(out, "  cause: {cause}");
    }
    for hint in d.hints() {
        let _ = writeln!(out, "hint: {hint}");
    }
    out
}

fn key(at: &Location) -> String {
    match at {
        Location::Workspace(path) => path.clone(),
        Location::Git { url, commit, path } => format!("{url}@{commit}/{path}"),
    }
}

impl Source for World {
    fn refs(&mut self, url: &str) -> Result<Refs, SourceError> {
        let refs = self.refs.get(url).cloned();
        let refs = refs.ok_or_else(|| {
            SourceError::new(
                zan_errors::Code::GitNotFound,
                format!("no repository {url}"),
            )
        })?;
        Ok(Refs {
            head: Some("refs/heads/main".to_owned()),
            refs,
        })
    }

    fn commit(&mut self, url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        if self.offline.contains(oid) {
            return Err(SourceError::new(
                zan_errors::Code::HostUnreachable,
                "no network",
            ));
        }
        let top = format!("{url}@{oid}/");
        let known = self.has(&top);
        Ok(known.then(|| oid.to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        Ok(self.files.get(&key(at)).map(|t| t.clone().into_bytes()))
    }

    fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
        let key = key(at);
        let dir = format!("{}/", key.trim_end_matches("/."));
        Ok(self.files.contains_key(&key) || self.has(&dir))
    }

    fn requires(
        &mut self,
        _: &Name,
        at: &Location,
        _: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        Ok(self.lakefiles.get(&key(at)).cloned().unwrap_or_default())
    }

    fn reservoir_package(&mut self, _: &str, name: &str) -> Result<Option<Package>, SourceError> {
        Ok(Some(Package {
            name: name.to_owned(),
            full_name: format!("t/{name}"),
            git: Some(GitSource {
                url: url(name),
                github_url: None,
                default_branch: Some("main".to_owned()),
                sub_dir: None,
            }),
        }))
    }

    fn reservoir_versions(&mut self, scope: &str, name: &str) -> Result<Vec<Version>, SourceError> {
        let versions = self.versions.get(&format!("{scope}/{name}"));
        Ok(versions.cloned().unwrap_or_default())
    }
}

fn git(repo: &str, rev: &str) -> Require {
    Require {
        name: name(repo),
        scope: String::new(),
        version: InputVer::Git(rev.to_owned()),
        source: Some(RequireSource::Git {
            url: url(repo),
            rev: Some(rev.to_owned()),
            sub_dir: None,
        }),
    }
}

fn range(repo: &str, range: &str) -> Require {
    Require {
        name: name(repo),
        scope: "t".to_owned(),
        version: InputVer::parse(range).unwrap(),
        source: None,
    }
}

fn input(requires: Vec<Require>) -> Input {
    let mut root = Root::new(name("project"));
    root.requires = requires;
    Input {
        root,
        to_update: Vec::new(),
        keep_pins: false,
        update_toolchain: true,
        url_map: BTreeMap::new(),
        clones: BTreeMap::new(),
    }
}

fn commits(solution: &Solution) -> Vec<(String, String)> {
    let commit = |e: &PackageEntry| match &e.source {
        zan_manifest::Source::Git { rev, .. } => rev[..7].to_owned(),
        zan_manifest::Source::Path { dir, .. } => dir.clone(),
    };
    let picks = solution.picks.iter();
    picks
        .map(|p| (p.entry.name.to_string_unescaped(), commit(&p.entry)))
        .collect()
}

/// `mathlib` and `aesop` need different tags of `batteries`.
fn two_tags() -> World {
    let mut w = World::default();
    w.project_toolchain("leanprover/lean4:v4.37.0");
    w.commit("batteries", 0x11, "leanprover/lean4:v4.36.0", &[]);
    w.commit("batteries", 0x12, "leanprover/lean4:v4.37.0", &[]);
    w.tag("batteries", "v4.36.0", 0x11);
    w.tag("batteries", "v4.37.0", 0x12);
    let new = ("batteries", "batteries", 0x12, Some("v4.37.0"), false);
    let old = ("batteries", "batteries", 0x11, Some("v4.36.0"), false);
    w.commit("mathlib", 0x21, "leanprover/lean4:v4.37.0", &[new]);
    w.tag("mathlib", "v4.37.0", 0x21);
    w.commit("aesop", 0x31, "leanprover/lean4:v4.36.0", &[old]);
    w.branch("aesop", "master", 0x31);
    w
}

#[test]
fn different_commits() {
    let w = two_tags();
    let mut input = input(vec![git("mathlib", "v4.37.0"), git("aesop", "master")]);
    assert_eq!(
        w.conflict(&input),
        r#"error[Z0401]: `aesop` and `mathlib` need different commits of `batteries`
  `aesop` needs `batteries` at `v4.36.0` (commit 0000011): see its `lake-manifest.json`
  `mathlib` needs `batteries` at `v4.37.0` (commit 0000012): see its `lake-manifest.json`
  Your `lakefile.toml` requires `aesop` at `master` and `mathlib` at `v4.37.0`
hint: Add a `require` of `batteries` to `lakefile.toml`, so that all packages use one commit:
    [[require]]
    name = "batteries"
    git = "https://example.com/batteries"
    rev = "v4.37.0"
"#
    );

    // The hint is right, and the fix is data too.
    let Err(SolveError::Conflict(conflict)) = w.solve(&input) else {
        panic!("a conflict");
    };
    assert_eq!(conflict.fixes, [Fix::Require(git("batteries", "v4.37.0"))]);
    input.root.config_file = "lakefile.lean".to_owned();
    assert!(w.conflict(&input).ends_with(
        "to `lakefile.lean`, so that all packages use one commit:\n    \
         require batteries from git \"https://example.com/batteries\" @ \"v4.37.0\"\n"
    ));
    input.root.requires.push(git("batteries", "v4.37.0"));
    let solution = w.solve(&input).unwrap();
    let expect = [
        ("batteries", "0000012"),
        ("aesop", "0000031"),
        ("mathlib", "0000021"),
    ];
    assert_eq!(
        commits(&solution),
        expect.map(|(a, b)| (a.to_owned(), b.to_owned()))
    );
}

/// Each version of `aesop` agrees with one version of `mathlib` on
/// `batteries`, and with the other version on `cli`.
#[test]
fn no_single_cause() {
    let mut w = two_tags();
    for (n, tag) in [(1, "v1"), (2, "v2")] {
        w.commit("cli", 0x50 + n, "leanprover/lean4:v4.36.0", &[]);
        w.tag("cli", tag, 0x50 + n);
    }
    let batteries = [
        ("batteries", "batteries", 0x11, Some("v4.36.0"), false),
        ("batteries", "batteries", 0x12, Some("v4.37.0"), false),
    ];
    let cli = [
        ("cli", "cli", 0x51, Some("v1"), false),
        ("cli", "cli", 0x52, Some("v2"), false),
    ];
    let lean = "leanprover/lean4:v4.36.0";
    w.commit("aesop", 0x31, lean, &[batteries[0], cli[0]]);
    w.commit("aesop", 0x32, lean, &[batteries[1], cli[1]]);
    w.commit("mathlib", 0x21, lean, &[batteries[0], cli[1]]);
    w.commit("mathlib", 0x22, lean, &[batteries[1], cli[0]]);
    for (repo, first) in [("aesop", 0x31), ("mathlib", 0x21)] {
        w.version(repo, "1.0.0", 2024, first);
        w.version(repo, "1.1.0", 2025, first + 1);
    }
    let input = input(vec![range("aesop", "^1.0"), range("mathlib", "^1.0")]);
    assert_eq!(
        w.conflict(&input),
        r"error[Z0401]: `mathlib` and `aesop` have no versions that fit all the requirements
  `mathlib` 1.1.0 needs `batteries` at `v4.37.0` (commit 0000012): see its `lake-manifest.json`
  `mathlib` 1.1.0 needs `cli` at `v1` (commit 0000051): see its `lake-manifest.json`
  `mathlib` 1.0.0 needs `batteries` at `v4.36.0` (commit 0000011): see its `lake-manifest.json`
  `mathlib` 1.0.0 needs `cli` at `v2` (commit 0000052): see its `lake-manifest.json`
  `aesop` 1.1.0 needs `batteries` at `v4.37.0` (commit 0000012): see its `lake-manifest.json`
  `aesop` 1.1.0 needs `cli` at `v2` (commit 0000052): see its `lake-manifest.json`
  and 2 more requirements
  Your `lakefile.toml` requires `mathlib` in the range `^1.0` and `aesop` in the range `^1.0`
hint: Use another `rev` of `mathlib` or `aesop` in `lakefile.toml`
"
    );
}

#[test]
fn different_repositories() {
    let mut w = two_tags();
    w.commit("batteries-fork", 0x13, "leanprover/lean4:v4.36.0", &[]);
    w.branch("batteries-fork", "main", 0x13);
    let fork = ("batteries", "batteries-fork", 0x13, Some("main"), false);
    w.commit("aesop", 0x31, "leanprover/lean4:v4.36.0", &[fork]);
    let input = input(vec![git("mathlib", "v4.37.0"), git("aesop", "master")]);
    assert_eq!(
        w.conflict(&input),
        r#"error[Z0405]: `aesop` and `mathlib` need `batteries` from different repositories
  `aesop` needs `batteries` from `https://example.com/batteries-fork` at `main` (commit 0000013 or newer): see its `lake-manifest.json`
  `mathlib` needs `batteries` from `https://example.com/batteries` at `v4.37.0` (commit 0000012): see its `lake-manifest.json`
  Your `lakefile.toml` requires `aesop` at `master` and `mathlib` at `v4.37.0`
hint: Add a `require` of `batteries` to `lakefile.toml`, so that all packages use one commit:
    [[require]]
    name = "batteries"
    git = "https://example.com/batteries"
    rev = "v4.37.0"
"#
    );
}

#[test]
fn a_moved_repository_is_one_repository() {
    let mut w = two_tags();
    w.commit("std4", 0x12, "leanprover/lean4:v4.37.0", &[]);
    w.tag("std4", "v4.36.0", 0x11);
    w.tag("std4", "v4.37.0", 0x12);
    let old = ("batteries", "std4", 0x11, Some("main"), false);
    w.commit("std4", 0x11, "leanprover/lean4:v4.36.0", &[]);
    w.commit("aesop", 0x31, "leanprover/lean4:v4.36.0", &[old]);
    let input = input(vec![git("mathlib", "v4.37.0"), git("aesop", "master")]);
    let solution = w.solve(&input).unwrap();
    assert!(commits(&solution).contains(&("batteries".to_owned(), "0000012".to_owned())));
    let notices: Vec<String> = solution.notices.iter().map(ToString::to_string).collect();
    assert_eq!(
        notices,
        [
            "lake update would choose `batteries` commit 0000011 (from the manifest of `aesop`); \
          zan chose commit 0000012"
        ]
    );
}

#[test]
fn toolchain_of_the_project() {
    let mut w = two_tags();
    w.project_toolchain("leanprover/lean4:v4.36.0");
    let mut input = input(vec![git("mathlib", "v4.37.0")]);
    input.update_toolchain = false;
    assert_eq!(
        w.conflict(&input),
        r"error[Z0403]: `mathlib` needs another Lean version than your project
  `mathlib` needs Lean `v4.37.0` or newer: see its `lean-toolchain`
  Your project has Lean `v4.36.0`: see `lean-toolchain`
  Your `lakefile.toml` requires `mathlib` at `v4.37.0`
hint: Write `leanprover/lean4:v4.37.0` in `lean-toolchain`
"
    );
    input.update_toolchain = true;
    let solution = w.solve(&input).unwrap();
    let tc = solution.toolchain.unwrap().to_string();
    assert_eq!(tc, "leanprover/lean4:v4.37.0");
}

#[test]
fn different_toolchains() {
    let mut w = World::default();
    w.project_toolchain("leanprover/lean4:v4.36.0");
    w.manifest("plugin", 0x41, "leanprover/lean4:v4.36.0", true, &[]);
    w.tag("plugin", "v1", 0x41);
    w.manifest("plugin", 0x42, "leanprover/lean4:v4.37.0", true, &[]);
    w.tag("plugin", "v2", 0x42);
    w.commit("aesop", 0x31, "leanprover/lean4:v4.37.0", &[]);
    w.branch("aesop", "master", 0x31);
    w.branch("plugin", "main", 0x42);
    let input = input(vec![git("plugin", "v1"), git("aesop", "master")]);
    assert_eq!(
        w.conflict(&input),
        r#"error[Z0403]: `aesop` and `plugin` need different Lean versions
  `aesop` needs Lean `v4.37.0` or newer: see its `lean-toolchain`
  `plugin` needs Lean `v4.36.0` and no other version: see its `lean-toolchain`
  Your project has Lean `v4.36.0`: see `lean-toolchain`
  Your `lakefile.toml` requires `aesop` at `master` and `plugin` at `v1`
hint: Change the `require` of `plugin` in `lakefile.toml` to:
    [[require]]
    name = "plugin"
    git = "https://example.com/plugin"
    rev = "v2"
"#
    );
}

#[test]
fn exact_toolchain() {
    let mut w = two_tags();
    w.commit("cli", 0x51, "leanprover/lean4:v4.36.0", &[]);
    w.tag("cli", "v1", 0x51);
    let input = input(vec![git("cli", "v1"), git("mathlib", "v4.37.0")]);
    w.solve(&input).unwrap();
    let options = Options {
        exact_toolchain: true,
    };
    let e = w.solve_with(&input, options).unwrap_err();
    assert_eq!(
        text(&e),
        r"error[Z0403]: `cli` needs another Lean version than your project
  `cli` needs Lean `v4.36.0` and no other version: see its `lean-toolchain`
  Your project has Lean `v4.37.0`: see `lean-toolchain`
  Your `lakefile.toml` requires `cli` at `v1`
hint: Use another `rev` of `cli` in `lakefile.toml`
"
    );
}

#[test]
fn no_version_in_the_range() {
    let mut w = World::default();
    w.version("aesop", "1.0.0", 2025, 1);
    assert_eq!(
        w.conflict(&input(vec![range("aesop", "^2.0")])),
        "error[Z0404]: t/aesop: version `^2.0` not found on Reservoir\n\
         hint: Change the version range of the `require`\n"
    );
}

/// `aesop` 1.2.0 and 1.1.0 need a `batteries` that `mathlib` does not have.
fn versions(good: bool) -> World {
    let mut w = two_tags();
    let old = ("batteries", "batteries", 0x11, Some("v4.36.0"), false);
    let new = ("batteries", "batteries", 0x12, Some("v4.37.0"), false);
    let first = if good { new } else { old };
    w.commit("aesop", 0x33, "leanprover/lean4:v4.36.0", &[first]);
    w.commit("aesop", 0x32, "leanprover/lean4:v4.36.0", &[old]);
    w.version("aesop", "1.0.0", 2023, 0x33);
    w.version("aesop", "1.2.0", 2025, 0x31);
    w.version("aesop", "1.1.0", 2024, 0x32);
    w
}

#[test]
fn an_older_version_can_fit() {
    let input = input(vec![range("aesop", "^1.0"), git("mathlib", "v4.37.0")]);
    let solution = versions(true).solve(&input).unwrap();
    let aesop = &solution.picks[1];
    let version = "1.0.0".to_owned();
    assert_eq!(aesop.origin, Origin::Reservoir { version });
    assert_eq!(aesop.origin.to_string(), "version 1.0.0 on Reservoir");
    let by = "mathlib".to_owned();
    assert_eq!(solution.picks[2].origin, Origin::Pin { by });

    assert_eq!(
        versions(false).conflict(&input),
        r#"error[Z0401]: `mathlib` and `aesop` need different commits of `batteries`
  `mathlib` needs `batteries` at `v4.37.0` (commit 0000012): see its `lake-manifest.json`
  `aesop` 1.2.0 needs `batteries` at `v4.36.0` (commit 0000011): see its `lake-manifest.json`
  `aesop` 1.1.0 needs `batteries` at `v4.36.0` (commit 0000011): see its `lake-manifest.json`
  `aesop` 1.0.0 needs `batteries` at `v4.36.0` (commit 0000011): see its `lake-manifest.json`
  Your `lakefile.toml` requires `mathlib` at `v4.37.0` and `aesop` in the range `^1.0`
hint: Add a `require` of `batteries` to `lakefile.toml`, so that all packages use one commit:
    [[require]]
    name = "batteries"
    git = "https://example.com/batteries"
    rev = "v4.37.0"
"#
    );
}

/// Lake takes the newest version, and stops if its commit is gone. The
/// solver takes another version, if Lake clones and if Lake fetches.
#[test]
fn the_commit_of_a_version_is_gone() {
    let one = input(vec![range("aesop", "^1.0")]);
    let two = input(vec![range("aesop", "^1.0"), git("mathlib", "v4.37.0")]);
    let aesop = |w: &World, input: &Input| {
        let commits = commits(&w.solve(input).unwrap());
        let aesop = commits.into_iter().find(|c| c.0 == "aesop");
        u32::from_str_radix(&aesop.unwrap().1, 16).unwrap()
    };
    for clones in [true, false] {
        let mut w = versions(true);
        w.clones = clones;
        let without = |mut w: World, gone: &[u32]| {
            for commit in gone {
                let dir = at("aesop", *commit);
                w.files.retain(|file, _| !file.starts_with(&dir));
            }
            w
        };
        // The versions 1.0.0, 1.1.0 and 1.2.0 are 0x33, 0x32 and 0x31. Only
        // 1.0.0 fits with mathlib.
        for (gone, best) in [(0x32, 0x31), (0x31, 0x32)] {
            let w = without(w.clone(), &[gone]);
            assert_eq!((aesop(&w, &one), aesop(&w, &two)), (best, 0x33));
        }
        let all = without(w.clone(), &[0x31, 0x32, 0x33]);
        // The error of Lake, for the newest version.
        let message = all.conflict(&one);
        assert!(message.starts_with("error[Z0109]"), "{message}");
        assert!(message.contains(&sha(0x31)), "{message}");

        // With no answer from the remote, a later run can give another
        // solution, so the solver stops.
        w.offline.insert(sha(0x32));
        assert!(matches!(w.solve(&two), Err(SolveError::Read(_))));
    }
}

#[test]
fn update_of_one_package() {
    let mut w = two_tags();
    let old = ("batteries", "batteries", 0x11, Some("v4.36.0"), false);
    w.commit("mathlib", 0x20, "leanprover/lean4:v4.36.0", &[old]);
    let project = [
        ("aesop", "aesop", 0x31, Some("master"), false),
        ("mathlib", "mathlib", 0x20, Some("v4.36.0"), false),
        ("batteries", "batteries", 0x11, Some("v4.36.0"), true),
    ];
    w.commit("project", 1, "", &project);
    let manifest = w.files[&format!("{}lake-manifest.json", at("project", 1))].clone();
    w.files.insert("lake-manifest.json".to_owned(), manifest);
    let new = ("batteries", "batteries", 0x12, Some("v4.37.0"), false);
    w.commit("aesop", 0x32, "leanprover/lean4:v4.37.0", &[new]);
    w.branch("aesop", "master", 0x32);
    let mut input = input(vec![git("mathlib", "v4.37.0"), git("aesop", "master")]);
    input.to_update = vec![name("aesop")];
    assert_eq!(
        w.conflict(&input),
        r"error[Z0401]: `aesop` and `mathlib` need different commits of `batteries`
  `aesop` needs `batteries` at `v4.37.0` (commit 0000012): see its `lake-manifest.json`
  `mathlib` needs `batteries` at `v4.36.0` (commit 0000011): see its `lake-manifest.json`
  Your `lakefile.toml` requires `aesop` at `master` and `mathlib` as in the manifest
hint: Update all packages, and not only some of them
"
    );
    input.to_update.clear();
    w.solve(&input).unwrap();
}

#[test]
fn a_missing_commit_and_unknown_requirements() {
    let mut w = two_tags();
    let gone = ("batteries", "batteries", 0x19, None, false);
    w.commit("aesop", 0x31, "leanprover/lean4:v4.36.0", &[gone]);
    let input = input(vec![git("aesop", "master")]);
    assert_eq!(
        w.conflict(&input),
        "error[Z0305]: batteries: package directory not found: .lake/packages/batteries\n"
    );

    let manifest = format!("{}lake-manifest.json", at("aesop", 0x31));
    w.files.remove(&manifest);
    let solution = w.solve(&input).unwrap();
    assert_eq!(commits(&solution).len(), 1);
    assert_eq!(
        solution.notices[0].to_string(),
        "The requirements of `aesop` are unknown: it has no lake-manifest.json, \
         and only Lean can read a lakefile.lean"
    );

    // zan can read a `lakefile.toml`.
    let toml = format!("{}lakefile.toml", at("aesop", 0x31));
    let lean = format!("{}lakefile.lean", at("aesop", 0x31));
    w.files.remove(&lean);
    w.files.insert(toml.clone(), String::new());
    w.lakefiles.insert(toml, vec![git("batteries", "v4.37.0")]);
    let solution = w.solve(&input).unwrap();
    assert_eq!(solution.notices, []);
    assert_eq!(commits(&solution)[1].1, "0000012");
}

#[test]
fn the_solution_gets_steps_and_the_packages_that_no_manifest_has() {
    let mut w = two_tags();
    let input = input(vec![git("mathlib", "v4.37.0")]);
    let solution = w.solve(&input).unwrap();
    let done = w.complete(&input, &solution);
    assert_eq!(done.resolution.text, solution.text);
    assert_eq!(done.unchecked(), None);
    let checkout = |repo: &str, commit| Step::Checkout {
        dir: format!(".lake/packages/{repo}"),
        url: url(repo),
        commit: sha(commit),
    };
    let steps = [checkout("mathlib", 0x21), checkout("batteries", 0x12)];
    assert_eq!(done.resolution.steps, steps);
    let from = &done.resolution.origins[&name("batteries")];
    assert_eq!(*from, origin::Origin::Manifest(name("mathlib")));

    // The lakefile of `batteries` has a `require` that no manifest has.
    let lakefile = format!("{}lakefile.lean", at("batteries", 0x12));
    let requires = vec![git("aesop", "master")];
    w.lakefiles.insert(lakefile, requires);
    let done = w.complete(&input, &solution);
    assert_eq!(done.added, ["aesop"]);
    assert_eq!(done.resolution.steps[2], checkout("aesop", 0x31));
    let entries = &done.resolution.manifest.packages;
    assert!(entries[2].name == name("aesop") && entries[2].inherited);
    assert_eq!(
        diagnostic(&done.unchecked().unwrap()),
        "warning[Z0411]: zan did not check all the requirements of the dependencies
  zan chose `aesop` as `lake update` does, because the solver did not find it in the manifests
hint: Run `lake build` to see if the packages compile together
"
    );

    // `mathlib` has no manifest, and only Lean can read its lakefile.
    let dir = at("mathlib", 0x21);
    w.files.remove(&format!("{dir}lake-manifest.json"));
    let solution = w.solve(&input).unwrap();
    assert_eq!(w.complete(&input, &solution).unchecked(), None);
    let requires = vec![git("aesop", "master"), git("batteries", "v4.37.0")];
    w.lakefiles.insert(format!("{dir}lakefile.lean"), requires);
    let done = w.complete(&input, &solution);
    assert_eq!(
        diagnostic(&done.unchecked().unwrap()),
        "warning[Z0411]: zan did not check all the requirements of the dependencies
  zan did not check what `mathlib` needs: it has no lake-manifest.json, and only Lean can read a lakefile.lean
  zan chose `batteries`, `aesop` as `lake update` does, because the solver did not find them in the manifests
hint: Run `lake build` to see if the packages compile together
"
    );
}

/// A generator of numbers with a seed (`splitmix64`).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        u32::try_from((z ^ (z >> 31)) % u64::from(n)).unwrap()
    }

    fn one_in(&mut self, n: u32) -> bool {
        self.below(n) == 0
    }
}

/// How a manifest asks for a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Exact,
    Newer,
}

/// A commit of a direct dependency or of a leaf, in the terms of the rules.
#[derive(Debug, Clone)]
struct Fact {
    commit: u32,
    /// The year of a version of a direct dependency.
    year: u32,
    lean: u32,
    fixed: bool,
    /// The own requirements: package, commit, how.
    needs: Vec<(usize, u32, Ask)>,
    /// All the packages in the manifest, with the commit.
    lists: Vec<(usize, u32)>,
}

/// A random problem.
#[derive(Debug)]
struct Problem {
    world: World,
    input: Input,
    /// The commits that each direct dependency can have.
    directs: Vec<Vec<Fact>>,
    /// The good commits of each leaf. A commit that is not there is gone.
    leaves: Vec<BTreeMap<u32, Fact>>,
    /// The leaf that the root requires, and its commit.
    settled: Option<(usize, u32)>,
    lean: Option<u32>,
}

const LEAVES: usize = 3;

#[allow(clippy::too_many_lines)]
fn problem(seed: u64) -> Problem {
    let mut r = Rng(seed);
    // In half of the problems, the first leaf needs all the others, more
    // commits are gone, and the toolchains always fit. Then the choice of
    // versions often decides which manifests list a leaf.
    let tricky = r.one_in(2);
    let mut w = World::default();
    // In a quarter of the problems, the commits of some versions of the
    // direct dependencies are gone. In half of them, Lake clones.
    let mut versions = Rng(!seed);
    let mut gone_version = || seed % 4 == 3 && versions.one_in(3);
    w.clones = seed % 8 == 3;
    let leaf_commit = |leaf: usize, c: u32| 0x100 * (u32::try_from(leaf).unwrap() + 1) + c;
    let lean_name = |v: u32| format!("leanprover/lean4:v4.{v}.0");
    let mut leaves = vec![BTreeMap::new(); LEAVES];
    for leaf in (0..LEAVES).rev() {
        let repo = format!("l{leaf}");
        w.branch(&repo, "main", leaf_commit(leaf, 0));
        for c in 0..3 {
            let commit = leaf_commit(leaf, c);
            w.tag(&repo, &format!("v{c}"), commit);
            let gone = if tricky {
                leaf > 0 && r.one_in(2)
            } else {
                r.one_in(5)
            };
            if gone {
                continue;
            }
            let (mut needs, mut lists) = (Vec::new(), Vec::new());
            for other in leaf + 1..LEAVES {
                let commit = leaf_commit(other, r.below(3));
                if (tricky && leaf == 0) || r.one_in(2) {
                    needs.push((other, commit, Ask::Exact));
                    lists.push((other, commit));
                } else if r.one_in(4) {
                    lists.push((other, commit));
                }
            }
            let fact = Fact {
                commit,
                year: 0,
                lean: if tricky { 1 } else { 1 + r.below(4) },
                fixed: r.one_in(4),
                needs,
                lists,
            };
            write(&mut w, &repo, &fact, &lean_name(fact.lean));
            leaves[leaf].insert(commit, fact);
        }
    }
    let mut directs = Vec::new();
    let mut requires = Vec::new();
    for d in 0..=r.below(3) {
        let repo = format!("d{d}");
        w.branch(&repo, "main", 0);
        let mut facts = Vec::new();
        for v in 0..=r.below(4) {
            let mut needs = Vec::new();
            for leaf in 0..LEAVES {
                if r.one_in(3) {
                    let ask = if r.one_in(3) { Ask::Newer } else { Ask::Exact };
                    needs.push((leaf, leaf_commit(leaf, r.below(3)), ask));
                }
            }
            let mut lists: Vec<(usize, u32)> = needs.iter().map(|n| (n.0, n.1)).collect();
            for leaf in 0..LEAVES {
                if lists.iter().all(|l| l.0 != leaf) && r.one_in(3) {
                    lists.push((leaf, leaf_commit(leaf, r.below(3))));
                }
            }
            let fact = Fact {
                commit: 0x1000 * (d + 1) + v,
                year: 2020 + r.below(3),
                lean: if tricky { 1 } else { 1 + r.below(4) },
                fixed: r.one_in(5),
                needs,
                lists,
            };
            w.version(&repo, &format!("0.{v}.0"), fact.year, fact.commit);
            if !gone_version() {
                write(&mut w, &repo, &fact, &lean_name(fact.lean));
                facts.push(fact);
            }
        }
        requires.push(range(&repo, ">=0.0.0"));
        directs.push(facts);
    }
    let settled = r.one_in(4).then(|| {
        let (leaf, c) = (r.below(3) as usize, r.below(3));
        requires.push(git(&format!("l{leaf}"), &format!("v{c}")));
        (leaf, leaf_commit(leaf, c))
    });
    let lean = (!r.one_in(4)).then(|| if tricky { 1 } else { 1 + r.below(4) });
    if let Some(lean) = lean {
        w.project_toolchain(&lean_name(lean));
    }
    let mut input = input(requires);
    input.update_toolchain = !r.one_in(3);
    input.root.fixed_toolchain = r.one_in(8);
    Problem {
        world: w,
        input,
        directs,
        leaves,
        settled,
        lean,
    }
}

fn write(w: &mut World, repo: &str, fact: &Fact, toolchain: &str) {
    let names: Vec<String> = (0..LEAVES).map(|l| format!("l{l}")).collect();
    let tags: Vec<String> = fact
        .lists
        .iter()
        .map(|l| format!("v{}", l.1 & 0xff))
        .collect();
    let deps: Vec<Dep<'_>> = (fact.lists.iter().zip(&tags))
        .map(|(&(leaf, commit), tag)| {
            let own = fact.needs.iter().find(|n| n.0 == leaf);
            let rev = match own {
                Some((_, _, Ask::Newer)) => "main",
                _ => tag,
            };
            (
                &*names[leaf],
                &*names[leaf],
                commit,
                Some(rev),
                own.is_none(),
            )
        })
        .collect();
    w.manifest(repo, fact.commit, toolchain, fact.fixed, &deps);
}

impl Problem {
    /// Whether the choice fits all the rules. `leaves` has a commit for
    /// each leaf; the leaves that nothing needs do not count.
    fn fits(&self, directs: &[&Fact], leaves: &[Option<u32>], lean: Option<u32>) -> bool {
        let mut directs = directs.to_vec();
        if let Some((leaf, commit)) = self.settled {
            match self.leaves[leaf].get(&commit) {
                Some(fact) => directs.push(fact),
                None => return false,
            }
        }
        if let Some(lean) = lean {
            let have = self.lean.unwrap_or(0);
            let root = if self.input.update_toolchain && !self.input.root.fixed_toolchain {
                lean >= have
            } else {
                lean == have || self.lean.is_none()
            };
            let good = |d: &&Fact| lean == d.lean || (lean > d.lean && !d.fixed);
            if !root || !directs.iter().all(good) {
                return false;
            }
        }
        for (leaf, commit, ask) in directs.iter().flat_map(|d| &d.needs) {
            let lean = |c: &u32| self.leaves[*leaf].get(c).map(|f| f.lean);
            let same = leaves[*leaf] == Some(*commit);
            let newer = || leaves[*leaf].and_then(|c| lean(&c)) >= lean(commit);
            let good = same || (*ask == Ask::Newer && newer());
            if !good && self.settled.is_none_or(|s| s.0 != *leaf) {
                return false;
            }
        }
        // Each package that is needed must be there.
        let mut todo: Vec<usize> = directs.iter().flat_map(|d| &d.needs).map(|n| n.0).collect();
        let mut seen = BTreeSet::new();
        while let Some(leaf) = todo.pop() {
            if seen.insert(leaf) {
                match leaves[leaf].and_then(|c| self.leaves[leaf].get(&c)) {
                    Some(fact) => todo.extend(fact.needs.iter().map(|n| n.0)),
                    None => return false,
                }
            }
        }
        true
    }

    /// The commits of each leaf that a manifest lists, where the manifest
    /// is of a package that something needs. With `directs_first`, a leaf
    /// that a direct dependency lists has only the commits in the manifests
    /// of the direct dependencies. That is wrong, and only for counting.
    fn known(&self, directs_first: bool) -> Vec<BTreeSet<u32>> {
        let root = self.settled.and_then(|(l, c)| self.leaves[l].get(&c));
        let directs: Vec<&Fact> = self.directs.iter().flatten().chain(root).collect();
        let mut read = directs.clone();
        let mut known = Vec::new();
        // A leaf needs only the leaves after it.
        for leaf in 0..LEAVES {
            let lists = |facts: &[&Fact]| -> BTreeSet<u32> {
                let all = facts.iter().flat_map(|f| &f.lists);
                all.filter(|l| l.0 == leaf).map(|l| l.1).collect()
            };
            let mut commits = lists(&directs);
            if !directs_first || commits.is_empty() {
                commits = lists(&read);
            }
            match self.settled {
                Some((settled, commit)) if settled == leaf => commits = BTreeSet::from([commit]),
                _ if read.iter().any(|f| f.needs.iter().any(|n| n.0 == leaf)) => {
                    read.extend(commits.iter().filter_map(|c| self.leaves[leaf].get(c)));
                }
                _ => {}
            }
            known.push(commits);
        }
        known
    }

    /// The versions of the direct dependencies that are there, in all
    /// combinations.
    fn versions(&self) -> Vec<Vec<&Fact>> {
        let mut all: Vec<Vec<&Fact>> = vec![Vec::new()];
        for facts in &self.directs {
            all = (all.iter())
                .flat_map(|c| facts.iter().map(move |f| [&c[..], &[f]].concat()))
                .collect();
        }
        all
    }

    fn toolchains(&self) -> Vec<Option<u32>> {
        if self.lean.is_none() && !self.input.update_toolchain {
            vec![None]
        } else {
            (1..=4).map(Some).collect()
        }
    }

    /// Whether some commits of the other leaves fit with the commits
    /// `start` of the first leaves.
    fn completes(
        &self,
        directs: &[&Fact],
        start: &[Option<u32>],
        lean: Option<u32>,
        known: &[BTreeSet<u32>],
    ) -> bool {
        if start.len() == LEAVES {
            return self.fits(directs, start, lean);
        }
        let next = known[start.len()].iter().copied().map(Some).chain([None]);
        next.into_iter()
            .any(|c| self.completes(directs, &[start, &[c]].concat(), lean, known))
    }

    /// Try each choice.
    fn has_solution(&self, known: &[BTreeSet<u32>]) -> bool {
        self.versions().iter().any(|directs| {
            let mut leans = self.toolchains().into_iter();
            leans.any(|lean| self.completes(directs, &[], lean, known))
        })
    }

    /// The leaves that Lake takes with these direct dependencies, which are
    /// in the order of Lake, the last `require` first: for each
    /// leaf, the commit in the first manifest that lists it. `None` if one
    /// of the commits is gone.
    fn lakes_leaves(&self, directs: &[&Fact]) -> Option<Vec<Option<u32>>> {
        let mut queue = Vec::new();
        let mut leaves = vec![None; LEAVES];
        if let Some((leaf, commit)) = self.settled {
            leaves[leaf] = Some(commit);
            queue.push(self.leaves[leaf].get(&commit)?);
        }
        queue.extend(directs);
        let mut i = 0;
        while i < queue.len() {
            let fact = queue[i];
            for need in &fact.needs {
                if leaves[need.0].is_none() {
                    let mut lists = queue.iter().flat_map(|f| &f.lists);
                    let commit = lists.find(|l| l.0 == need.0)?.1;
                    leaves[need.0] = Some(commit);
                    queue.push(self.leaves[need.0].get(&commit)?);
                }
            }
            i += 1;
        }
        Some(leaves)
    }

    /// Check a solution. The result tells if it has a leaf that only the
    /// manifests of other leaves list, while a version that is not chosen
    /// lists another commit of it that is there.
    fn check(&self, solution: &Solution, known: &[BTreeSet<u32>]) -> bool {
        let mut directs = Vec::new();
        let mut leaves = vec![None; LEAVES];
        // The facts in the order of the manifest, which is that of Lake.
        let mut order = Vec::new();
        for (name, commit) in commits(solution) {
            let commit = u32::from_str_radix(&commit, 16).unwrap();
            let i: usize = name[1..].parse().unwrap();
            if name.starts_with('d') {
                let fact = self.directs[i].iter().find(|f| f.commit == commit);
                directs.push(fact.unwrap());
                order.push(fact.unwrap());
            } else {
                leaves[i] = Some(commit);
                order.extend(self.leaves[i].get(&commit));
            }
        }
        let lean = solution.toolchain.as_ref().map(|tc| {
            let text = tc.to_string();
            text["leanprover/lean4:v4.".len()..][..1].parse().unwrap()
        });
        assert_eq!(directs.len(), self.directs.len());
        assert!(
            self.fits(&directs, &leaves, lean),
            "the solution breaks a rule\n{}",
            solution.text
        );

        let first = self.directs.len() + usize::from(self.settled.is_some());
        let mut third = false;
        for leaf in 0..LEAVES {
            if leaves[leaf].is_none() || self.settled.is_some_and(|s| s.0 == leaf) {
                continue;
            }
            // The first commit in the order of Lake that fits, with the
            // leaves before it as they are.
            let lists = |facts: &[&Fact]| -> Vec<u32> {
                let all = facts.iter().flat_map(|f| &f.lists);
                all.filter(|l| l.0 == leaf).map(|l| l.1).collect()
            };
            let best = lists(&order).into_iter().find(|c| {
                let start = [&leaves[..leaf], &[Some(*c)]].concat();
                self.completes(&directs, &start, lean, known)
            });
            assert!(
                best.is_none() || best == leaves[leaf],
                "l{leaf} is not at the first commit that fits, {best:x?}\n{}",
                solution.text
            );
            let all: Vec<&Fact> = self.directs.iter().flatten().collect();
            let other = |c: &u32| Some(*c) != leaves[leaf] && self.leaves[leaf].contains_key(c);
            third |= lists(&order[..first]).is_empty() && lists(&all).iter().any(other);
        }

        // If what Lake takes with the newest versions fits, it is the
        // solution.
        let newest: Vec<&Fact> = (self.directs.iter().rev())
            .map(|d| d.iter().max_by_key(|f| (f.year, f.commit)).unwrap())
            .collect();
        if let Some(lakes) = self.lakes_leaves(&newest) {
            let mut leans = self.toolchains().into_iter();
            if leans.any(|lean| self.fits(&newest, &lakes, lean)) {
                let commits = |d: &[&Fact]| d.iter().map(|f| f.commit).collect::<Vec<u32>>();
                assert_eq!((commits(&directs), &leaves), (commits(&newest), &lakes));
            }
        }
        third
    }
}

/// The seeds of the random problems. For a longer run, `ZAN_SEED_FIRST`
/// sets the first seed and `ZAN_SEEDS` the number of seeds.
fn seeds(default: u64) -> std::ops::Range<u64> {
    let var = |name: &str| std::env::var(name).ok().and_then(|s| s.parse().ok());
    let first = var("ZAN_SEED_FIRST").unwrap_or(0);
    first..first + var("ZAN_SEEDS").unwrap_or(default)
}

/// Print the seed at once when a check fails. The harness keeps the output
/// of a test until all the tests end.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let line = format!("the test failed with seed {}\n", self.0);
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
    }
}

/// On small random graphs, the solver has a solution when a brute-force
/// search has one, the solution fits the rules, and the hint of a conflict
/// is true.
#[test]
#[allow(clippy::print_stdout)]
fn the_solver_agrees_with_brute_force() {
    let (mut solved, mut conflicts, mut fixed) = (0, 0, 0);
    let (mut gone, mut reversed, mut third) = (0, 0, 0);
    // The later seeds found errors in the first forms of the solver.
    let default = std::env::var_os("ZAN_SEEDS").is_none();
    let known = [812, 3678, 3904, 8697].into_iter().filter(|_| default);
    for seed in seeds(600).chain(known) {
        let _print = Seed(seed);
        let p = problem(seed);
        let known = p.known(false);
        let exists = p.has_solution(&known);
        let missing = |(leaf, commits): (usize, &BTreeSet<u32>)| {
            commits.iter().any(|c| !p.leaves[leaf].contains_key(c))
        };
        gone += u32::from(known.iter().enumerate().any(missing));
        reversed += u32::from(exists && !p.has_solution(&p.known(true)));
        match p.world.solve(&p.input) {
            Ok(solution) => {
                assert!(exists, "seed {seed}: brute force has no solution");
                let done = p.world.complete(&p.input, &solution);
                assert_eq!(done.resolution.text, solution.text, "seed {seed}");
                third += u32::from(p.check(&solution, &known));
                solved += 1;
            }
            Err(e) => {
                assert!(!exists, "seed {seed}: there is a solution\n{}", text(&e));
                conflicts += 1;
                let SolveError::Conflict(conflict) = e else {
                    continue;
                };
                assert!(!conflict.details.is_empty(), "seed {seed}");
                if conflict.fixes.is_empty() {
                    continue;
                }
                let (mut world, mut input) = (p.world.clone(), p.input.clone());
                for fix in &conflict.fixes {
                    match fix {
                        Fix::Require(dep) => {
                            let requires = &mut input.root.requires;
                            requires.retain(|r| r.name != dep.name);
                            requires.push(dep.clone());
                        }
                        Fix::Toolchain(tc) => world.project_toolchain(&tc.to_string()),
                        Fix::UpdateAll => input.to_update.clear(),
                    }
                }
                let result = world.solve(&input);
                assert!(result.is_ok(), "seed {seed}: the hint is wrong");
                fixed += 1;
            }
        }
    }
    println!("{solved} solved, {conflicts} conflicts, {fixed} with a hint that ends the conflict");
    println!(
        "{gone} with a commit that is gone, {reversed} that need a commit that only an indirect \
         dependency lists, {third} where a version that is not chosen lists another commit"
    );
    if default {
        assert!(solved > 100 && conflicts > 100 && fixed > 20);
        assert!(gone > 100 && reversed > 10 && third > 10);
    }
}

/// The answer does not depend on the order of refs and versions, or on the
/// run.
#[test]
fn the_same_input_gives_the_same_answer() {
    for seed in seeds(200) {
        let _print = Seed(seed);
        let p = problem(seed);
        let first = p.world.solve(&p.input);
        assert_eq!(first, p.world.solve(&p.input), "seed {seed}");
        let mut other = p.world.clone();
        for refs in other.refs.values_mut() {
            refs.reverse();
        }
        for versions in other.versions.values_mut() {
            versions.reverse();
        }
        assert_eq!(first, other.solve(&p.input), "seed {seed}");
    }
}
