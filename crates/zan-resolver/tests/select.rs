//! Tests of the choice of a revision for a toolchain (spec 8.4.4), with
//! a fake repository and no network.

use std::collections::BTreeMap;

use zan_errors::Code;
use zan_reservoir::{Package, Version};
use zan_resolver::origin::Origin;
use zan_resolver::select::{
    Choice, Newest, Notice, Rule, SelectError, TAGS_TO_CHECK, ToolchainMatch, Wanted, at_rev,
    newest, newest_release, select,
};
use zan_resolver::{
    ConfigLang, Location, PinOf, Ref, Refs, Require, Source, SourceError, lasting_rev, pin_fits,
};
use zan_version::lake::ToolchainVer;

const URL: &str = "https://example.com/batteries";

/// A repository: the tip of `main`, tags, and the `lean-toolchain` of
/// each commit.
#[derive(Default)]
struct Repo {
    tip: Option<String>,
    tags: Vec<(String, String)>,
    /// The text of `lean-toolchain` (at `path`) for each commit.
    toolchains: BTreeMap<String, String>,
    /// The path of `lean-toolchain`.
    path: String,
    /// The text of `lake-manifest.json` for each commit that has one.
    manifests: BTreeMap<String, String>,
    /// The commits that `read` was called for.
    reads: Vec<String>,
}

impl Repo {
    fn new() -> Repo {
        Repo {
            path: "lean-toolchain".to_owned(),
            ..Repo::default()
        }
    }

    /// Add a tag on a new commit with this toolchain.
    fn tag(mut self, tag: &str, toolchain: &str) -> Repo {
        let commit = format!("commit-{tag}");
        self.tags.push((tag.to_owned(), commit.clone()));
        self.toolchains.insert(commit, toolchain.to_owned());
        self
    }

    /// Set the tip of `main` to a new commit with this toolchain.
    fn tip(mut self, toolchain: &str) -> Repo {
        self.tip = Some("commit-main".to_owned());
        self.toolchains
            .insert("commit-main".to_owned(), toolchain.to_owned());
        self
    }

    /// Give the commit of `tag` a manifest with these packages.
    fn manifest(mut self, tag: &str, packages: &[&str]) -> Repo {
        let entries: Vec<String> = packages
            .iter()
            .map(|name| {
                format!(
                    r#"{{"url": "https://example.com/{name}", "type": "git", "subDir": null,
                    "scope": "", "rev": "{}", "name": "{name}",
                    "manifestFile": "lake-manifest.json", "inputRev": null,
                    "inherited": false, "configFile": "lakefile.toml"}}"#,
                    "a".repeat(40)
                )
            })
            .collect();
        self.manifests.insert(
            format!("commit-{tag}"),
            format!(
                r#"{{"version": "1.1.0", "packagesDir": ".lake/packages",
                "packages": [{}], "name": "pkg", "lakeDir": ".lake"}}"#,
                entries.join(", ")
            ),
        );
        self
    }

    /// Add a commit with no tag.
    fn commit(mut self, commit: &str, toolchain: &str) -> Repo {
        self.toolchains
            .insert(commit.to_owned(), toolchain.to_owned());
        self
    }
}

impl Source for Repo {
    fn refs(&mut self, url: &str) -> Result<Refs, SourceError> {
        // Another URL is an empty repository.
        if url != URL {
            return Ok(Refs::default());
        }
        let mut refs: Vec<Ref> = self
            .tags
            .iter()
            .map(|(tag, commit)| Ref {
                name: format!("refs/tags/{tag}"),
                oid: commit.clone(),
                peeled: None,
            })
            .collect();
        if let Some(tip) = &self.tip {
            refs.push(Ref {
                name: "refs/heads/main".to_owned(),
                oid: tip.clone(),
                peeled: None,
            });
        }
        Ok(Refs {
            head: self.tip.as_ref().map(|_| "refs/heads/main".to_owned()),
            refs,
        })
    }

    fn commit(&mut self, _url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        Ok(self.toolchains.contains_key(oid).then(|| oid.to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        let Location::Git { url, commit, path } = at else {
            panic!("read of the workspace: {at:?}");
        };
        assert_eq!(url, URL);
        if path.ends_with("lake-manifest.json") {
            return Ok(self.manifests.get(commit).map(|m| m.clone().into_bytes()));
        }
        self.reads.push(commit.clone());
        if *path != self.path {
            return Ok(None);
        }
        Ok(self
            .toolchains
            .get(commit)
            .map(|t| format!("{t}\n").into_bytes()))
    }

    fn exists(&mut self, _at: &Location) -> Result<bool, SourceError> {
        unreachable!()
    }

    fn requires(
        &mut self,
        _name: &zan_imports::Name,
        _at: &Location,
        _lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        unreachable!()
    }

    fn reservoir_package(
        &mut self,
        _scope: &str,
        _name: &str,
    ) -> Result<Option<Package>, SourceError> {
        unreachable!()
    }

    fn reservoir_versions(
        &mut self,
        _scope: &str,
        _name: &str,
    ) -> Result<Vec<Version>, SourceError> {
        unreachable!()
    }
}

fn lean(tag: &str) -> String {
    format!("leanprover/lean4:{tag}")
}

fn tc(tag: &str) -> ToolchainVer {
    ToolchainVer::parse(&lean(tag))
}

fn batteries(versions: &[Version]) -> Wanted<'_> {
    Wanted {
        name: "batteries",
        url: URL,
        sub_dir: None,
        versions,
        mathlib: false,
    }
}

fn run(repo: &mut Repo, want: &str, mode: ToolchainMatch) -> Result<Choice, SelectError> {
    select(&batteries(&[]), &tc(want), mode, repo)
}

fn version(revision: &str, tag: Option<&str>, toolchain: &str, date: &str) -> Version {
    Version {
        version: "0.0.0".to_owned(),
        revision: revision.to_owned(),
        tag: tag.map(str::to_owned),
        toolchain: Some(lean(toolchain)),
        date: Some(date.to_owned()),
    }
}

#[test]
fn the_release_tag_comes_first() {
    let mut repo = Repo::new()
        .tag("v4.37.1", &lean("v4.37.1"))
        .tag("v4.38.0-rc2", &lean("v4.38.0-rc2"))
        .tip(&lean("v4.37.1"));
    let choice = run(&mut repo, "v4.37.1", ToolchainMatch::Strict).unwrap();
    assert_eq!(choice.rev, "v4.37.1");
    assert_eq!(choice.commit, "commit-v4.37.1");
    assert_eq!(choice.rule, Rule::ReleaseTag);
    assert_eq!(choice.toolchain, Some(tc("v4.37.1")));
    let notes: Vec<String> = choice.notices.iter().map(ToString::to_string).collect();
    assert_eq!(
        notes,
        [
            "batteries v4.38.0-rc2 is newer but needs leanprover/lean4:v4.38.0-rc2 (you have v4.37.1)"
        ]
    );
    assert!(choice.notices[0].to_diagnostic().is_none());
}

#[test]
fn a_release_tag_with_another_toolchain_is_skipped() {
    let mut repo = Repo::new()
        .tag("v4.37.1", &lean("v4.37.0"))
        .tag("v1.2.0", &lean("v4.37.1"))
        .tip(&lean("v4.37.1"));
    let choice = run(&mut repo, "v4.37.1", ToolchainMatch::Strict).unwrap();
    assert_eq!(choice.rev, "v1.2.0");
    assert_eq!(choice.rule, Rule::OtherTag);
    assert_eq!(choice.notices, []);
}

#[test]
fn reservoir_versions_go_newest_by_date() {
    let mut repo = Repo::new()
        .tag("v1.0.0", &lean("v4.37.1"))
        .tag("v1.1.0", &lean("v4.37.1"))
        .commit("c-new", &lean("v4.37.1"))
        .commit("c-lies", &lean("v4.36.0"))
        .tip(&lean("v4.38.0"));
    let versions = [
        // Reservoir says v4.37.1, but the commit says v4.36.0.
        version("c-lies", None, "v4.37.1", "2026-12-03T00:00:00Z"),
        version(
            "commit-v1.0.0",
            Some("v1.0.0"),
            "v4.37.1",
            "2026-12-01T00:00:00Z",
        ),
        version("c-new", None, "v4.37.1", "2026-12-02T00:00:00Z"),
        version("c-gone", None, "v4.37.1", "2026-12-04T00:00:00Z"),
        version(
            "commit-v1.1.0",
            Some("v1.1.0"),
            "v4.38.0",
            "2026-12-05T00:00:00Z",
        ),
    ];
    let choice = select(
        &batteries(&versions),
        &tc("v4.37.1"),
        ToolchainMatch::Strict,
        &mut repo,
    )
    .unwrap();
    // c-gone is not in the remote and c-lies has another toolchain, so
    // the newest is c-new, on the default branch.
    assert_eq!(choice.rev, "main");
    assert_eq!(choice.commit, "c-new");
    assert_eq!(choice.rule, Rule::Reservoir);

    let versions = [version(
        "commit-v1.0.0",
        Some("v1.0.0"),
        "v4.37.1",
        "2026-12-01T00:00:00Z",
    )];
    let choice = select(
        &batteries(&versions),
        &tc("v4.37.1"),
        ToolchainMatch::Strict,
        &mut repo,
    )
    .unwrap();
    assert_eq!(choice.rev, "v1.0.0");
    assert_eq!(choice.rule, Rule::Reservoir);
}

#[test]
fn only_the_newest_tags_are_read() {
    let mut repo = Repo::new();
    // v0.0.0 has the toolchain but is the oldest of 25 tags.
    for i in 0..25 {
        let want = if i == 0 { "v4.37.1" } else { "v4.36.0" };
        repo = repo.tag(&format!("v0.{i}.0"), &lean(want));
    }
    repo = repo.tip(&lean("v4.37.1"));
    let choice = run(&mut repo, "v4.37.1", ToolchainMatch::Strict).unwrap();
    assert_eq!(choice.rev, "main");
    assert_eq!(choice.commit, "commit-main");
    assert_eq!(choice.rule, Rule::BranchTip);
    assert!(!repo.reads.contains(&"commit-v0.0.0".to_owned()));
    // The newest tags, newest first, then the tip. Each commit is read
    // once.
    assert_eq!(repo.reads.len(), TAGS_TO_CHECK + 1);
    assert_eq!(repo.reads[0], "commit-v0.24.0");
    assert_eq!(repo.reads[1], "commit-v0.23.0");
}

#[test]
fn prefer_takes_an_older_toolchain_with_a_warning() {
    let mut repo = Repo::new()
        .tag("v1.0.0", &lean("v4.35.0"))
        .tag("v1.1.0", &lean("v4.36.0"))
        .tag("v1.2.0", &lean("v4.38.0"))
        .tag("nightly-build", "leanprover/lean4:nightly-2026-12-01")
        .tip(&lean("v4.38.0"));
    let choice = run(&mut repo, "v4.37.1", ToolchainMatch::Prefer).unwrap();
    assert_eq!(choice.rev, "v1.1.0");
    assert_eq!(choice.rule, Rule::Older);
    assert_eq!(choice.toolchain, Some(tc("v4.36.0")));
    let warning = &choice.notices[0];
    assert!(matches!(warning, Notice::OlderToolchain { .. }));
    assert_eq!(
        warning.to_string(),
        "batteries has no revision for leanprover/lean4:v4.37.1; using v1.1.0, which needs v4.36.0; \
         the newest, v1.2.0, needs v4.38.0"
    );
    assert_eq!(
        warning.to_diagnostic().unwrap().code(),
        Code::NewerNeedsToolchain
    );
}

#[test]
fn strict_lists_the_nearest_tags() {
    let mut repo = Repo::new()
        .tag("v1.0.0", &lean("v4.35.0"))
        .tag("v1.1.0", &lean("v4.36.0"))
        .tag("v1.2.0", &lean("v4.38.0"))
        .tag("v1.3.0", "")
        .tip(&lean("v4.39.0"));
    let err = run(&mut repo, "v4.37.1", ToolchainMatch::Strict).unwrap_err();
    assert_eq!(err.code(), Code::VersionNotFound);
    assert_eq!(
        err.to_string(),
        "batteries has no revision for leanprover/lean4:v4.37.1"
    );
    let diagnostic = err.to_diagnostic();
    assert_eq!(
        diagnostic.details(),
        [
            "v1.0.0 needs leanprover/lean4:v4.35.0",
            "v1.1.0 needs leanprover/lean4:v4.36.0",
            "v1.2.0 needs leanprover/lean4:v4.38.0",
        ]
    );
    assert_eq!(
        diagnostic.hints(),
        [
            "Run `zan toolchain pin v4.36.0` to change the toolchain of the project, \
             or give a revision with `--rev`"
        ]
    );

    // With no older one, the hint names the nearest newer one.
    let mut repo = Repo::new()
        .tag("v1.2.0", &lean("v4.38.0"))
        .tag("v1.3.0", &lean("v4.39.0"));
    let err = run(&mut repo, "v4.37.1", ToolchainMatch::Strict).unwrap_err();
    assert!(
        err.to_diagnostic().hints()[0].starts_with("Run `zan toolchain pin v4.38.0`"),
        "{:?}",
        err.to_diagnostic()
    );

    // With no toolchain to name, only `--rev` is left.
    let mut repo = Repo::new().tag("v1.0.0", "");
    let err = run(&mut repo, "v4.37.1", ToolchainMatch::Strict).unwrap_err();
    assert_eq!(
        err.to_diagnostic().hints(),
        ["Give a revision with `--rev`"]
    );
}

#[test]
fn the_default_takes_a_lower_patch_of_the_same_minor() {
    let mut repo = Repo::new()
        .tag("v4.36.0", &lean("v4.36.0"))
        .tag("v4.37.0-rc1", &lean("v4.37.0-rc1"))
        .tag("v4.37.0", &lean("v4.37.0"))
        .tag("v4.38.0-rc1", &lean("v4.38.0-rc1"))
        .manifest("v4.37.0", &["Qq"])
        .tip(&lean("v4.38.0-rc1"));
    let choice = run(&mut repo, "v4.37.1", ToolchainMatch::default()).unwrap();
    assert_eq!(choice.rev, "v4.37.0");
    assert_eq!(choice.commit, "commit-v4.37.0");
    assert_eq!(choice.rule, Rule::SameMinor);
    assert_eq!(choice.toolchain, Some(tc("v4.37.0")));
    let notes: Vec<String> = choice.notices.iter().map(ToString::to_string).collect();
    assert_eq!(
        notes,
        [
            "batteries has no revision for leanprover/lean4:v4.37.1; using v4.37.0, \
             which was made for v4.37.0",
            "batteries v4.38.0-rc1 is newer but needs leanprover/lean4:v4.38.0-rc1 \
             (you have v4.37.1)",
        ]
    );
    // They are notes, not warnings.
    assert!(choice.notices.iter().all(|n| n.to_diagnostic().is_none()));

    // An exact revision still comes first, and the highest patch is next.
    let repo = || {
        Repo::new()
            .tag("v4.37.0", &lean("v4.37.0"))
            .tag("v4.37.1", &lean("v4.37.1"))
            .tag("v1.0.0", &lean("v4.37.2"))
    };
    let choice = run(&mut repo(), "v4.37.2", ToolchainMatch::default()).unwrap();
    assert_eq!(
        (choice.rev.as_str(), choice.rule),
        ("v1.0.0", Rule::OtherTag)
    );
    let choice = run(&mut repo(), "v4.37.3", ToolchainMatch::default()).unwrap();
    assert_eq!(
        (choice.rev.as_str(), choice.rule),
        ("v1.0.0", Rule::SameMinor)
    );
    assert_eq!(choice.toolchain, Some(tc("v4.37.2")));
}

#[test]
fn the_release_tag_of_a_lower_patch_need_not_be_a_new_tag() {
    let mut repo = Repo::new().tag("v4.30.0", &lean("v4.30.0"));
    for i in 31..60 {
        let tag = format!("v4.{i}.0");
        repo = repo.tag(&tag, &lean(&tag));
    }
    let choice = run(&mut repo, "v4.30.1", ToolchainMatch::default()).unwrap();
    assert_eq!(choice.rev, "v4.30.0");
    // zan reads each commit once: the newest tags and the release tag.
    assert_eq!(repo.reads.len(), TAGS_TO_CHECK + 1);
}

#[test]
fn the_default_takes_a_reservoir_version_or_the_tip_of_a_lower_patch() {
    let mut repo = Repo::new()
        .commit("c-old", &lean("v4.37.0"))
        .tip(&lean("v4.38.0"));
    let versions = [version("c-old", None, "v4.37.0", "2026-12-01T00:00:00Z")];
    let choice = select(
        &batteries(&versions),
        &tc("v4.37.1"),
        ToolchainMatch::default(),
        &mut repo,
    )
    .unwrap();
    assert_eq!(
        (choice.rev.as_str(), choice.commit.as_str()),
        ("main", "c-old")
    );
    assert_eq!(choice.rule, Rule::SameMinor);

    let mut repo = Repo::new().tip(&lean("v4.37.0"));
    let choice = run(&mut repo, "v4.37.1", ToolchainMatch::default()).unwrap();
    assert_eq!(choice.commit, "commit-main");
    assert_eq!(choice.rule, Rule::SameMinor);
}

#[test]
fn the_default_takes_no_other_toolchain() {
    // Another minor version, a higher patch, a release candidate.
    let repo = || {
        Repo::new()
            .tag("v4.36.0", &lean("v4.36.0"))
            .tag("v4.37.0-rc1", &lean("v4.37.0-rc1"))
            .tag("v4.37.2", &lean("v4.37.2"))
            .tip("leanprover/lean4:nightly-2026-12-01")
    };
    for want in ["v4.37.1", "v4.37.0", "v4.37.2-rc1", "nightly-2026-12-02"] {
        let err = run(&mut repo(), want, ToolchainMatch::default()).unwrap_err();
        assert_eq!(err.code(), Code::VersionNotFound, "{want}");
    }
    // A project with a release candidate, also when a lower patch is there.
    let mut lower = Repo::new().tag("v4.37.0", &lean("v4.37.0"));
    let err = run(&mut lower, "v4.37.1-rc1", ToolchainMatch::default()).unwrap_err();
    assert_eq!(err.code(), Code::VersionNotFound);
}

#[test]
fn a_package_that_needs_mathlib_needs_the_exact_toolchain() {
    let mut repo = Repo::new()
        .tag("v4.37.0", &lean("v4.37.0"))
        .manifest("v4.37.0", &["batteries", "mathlib"]);
    let err = run(&mut repo, "v4.37.1", ToolchainMatch::default()).unwrap_err();
    assert_eq!(err.code(), Code::VersionNotFound);
    assert!(
        err.to_diagnostic().hints()[0].contains("`zan toolchain pin v4.37.0`"),
        "{err}"
    );
}

#[test]
fn ignore_takes_the_tip_and_reads_nothing() {
    let mut repo = Repo::new()
        .tag("v1.0.0", &lean("v4.35.0"))
        .tip(&lean("v4.39.0"));
    let choice = run(&mut repo, "v4.37.1", ToolchainMatch::Ignore).unwrap();
    assert_eq!(choice.rev, "main");
    assert_eq!(choice.commit, "commit-main");
    assert_eq!(choice.rule, Rule::Unchecked);
    assert_eq!(choice.toolchain, None);
    assert_eq!(repo.reads, Vec::<String>::new());

    let mut repo = Repo::new();
    let err = run(&mut repo, "v4.37.1", ToolchainMatch::Ignore).unwrap_err();
    assert_eq!(err.code(), Code::VersionNotFound);
}

#[test]
fn mathlib_lists_the_toolchains_with_tags() {
    let mut repo = Repo::new()
        .tag("v4.36.0", &lean("v4.36.0"))
        .tag("v4.37.0", &lean("v4.37.0"))
        .tag("v4.38.0", &lean("v4.38.0"))
        .tag(
            "nightly-testing-2026-12-01",
            "leanprover/lean4:nightly-2026-12-01",
        )
        .tip(&lean("v4.39.0-rc1"));
    let wanted = Wanted {
        name: "mathlib",
        mathlib: true,
        ..batteries(&[])
    };
    // The default does not take v4.37.0: its cache does not fit v4.37.1.
    let err = select(
        &wanted,
        &tc("v4.37.1"),
        ToolchainMatch::default(),
        &mut repo,
    )
    .unwrap_err();
    assert_eq!(err.code(), Code::NoMathlibTag);
    assert_eq!(
        err.to_diagnostic().hints(),
        [
            "Run `zan toolchain pin v4.37.0` to change the toolchain of the project, \
             or give a revision with `--rev`"
        ]
    );
    assert_eq!(
        err,
        SelectError::NoMathlibTag {
            toolchain: tc("v4.37.1"),
            nearest: vec![
                "v4.36.0".to_owned(),
                "v4.37.0".to_owned(),
                "v4.38.0".to_owned(),
            ],
        }
    );
}

#[test]
fn lean_toolchain_is_read_under_sub_dir() {
    let mut repo = Repo::new().tag("v1.0.0", &lean("v4.37.1"));
    repo.path = "pkg/lean-toolchain".to_owned();
    let wanted = Wanted {
        sub_dir: Some("./pkg/"),
        ..batteries(&[])
    };
    let choice = select(&wanted, &tc("v4.37.1"), ToolchainMatch::Strict, &mut repo).unwrap();
    assert_eq!(choice.rev, "v1.0.0");

    for bad in [
        "../x",
        "a/../../x",
        "a\\b",
        "C:/x",
        "/abs",
        "pkg.",
        "con",
        "a:b",
    ] {
        let wanted = Wanted {
            sub_dir: Some(bad),
            ..batteries(&[])
        };
        let err = select(&wanted, &tc("v4.37.1"), ToolchainMatch::Strict, &mut repo).unwrap_err();
        assert_eq!(err.code(), Code::UnsafePackagePath, "{bad}");
    }
}

#[test]
fn newest_release_skips_the_release_candidates() {
    let mut repo = Repo::new()
        .tag("v4.38.0", &lean("v4.38.0"))
        .tag("v4.39.0-rc1", &lean("v4.39.0-rc1"))
        .tip(&lean("v4.39.0"));
    let found = newest_release(&batteries(&[]), &mut repo).unwrap();
    assert_eq!((found.rev.as_str(), found.tag), ("v4.38.0", true));
    assert_eq!(found.toolchain, Some(tc("v4.38.0")));
    let found = newest(&batteries(&[]), &mut repo).unwrap();
    assert_eq!(found.rev, "v4.39.0-rc1");

    // With only release candidates, the newest tag wins.
    let mut repo = Repo::new()
        .tag("v4.39.0-rc1", &lean("v4.39.0-rc1"))
        .tag("v4.39.0-rc2", &lean("v4.39.0-rc2"));
    let found = newest_release(&batteries(&[]), &mut repo).unwrap();
    assert_eq!(found.rev, "v4.39.0-rc2");
}

#[test]
fn at_rev_reads_a_tag_a_branch_or_a_commit() {
    let sha = "a".repeat(40);
    let mut repo = Repo::new()
        .tag("v4.38.0", &lean("v4.38.0"))
        .tip(&lean("v4.39.0"))
        .commit(&sha, &lean("v4.37.0"));
    let found = at_rev(&batteries(&[]), "v4.38.0", &mut repo)
        .unwrap()
        .unwrap();
    assert_eq!((found.commit.as_str(), found.tag), ("commit-v4.38.0", true));
    assert_eq!(found.toolchain, Some(tc("v4.38.0")));
    let found = at_rev(&batteries(&[]), "main", &mut repo).unwrap().unwrap();
    assert_eq!((found.commit.as_str(), found.tag), ("commit-main", false));
    let found = at_rev(&batteries(&[]), &sha, &mut repo).unwrap().unwrap();
    assert_eq!(found.toolchain, Some(tc("v4.37.0")));
    // The resolver says what is wrong with a name that is not there.
    assert_eq!(at_rev(&batteries(&[]), "v9", &mut repo).unwrap(), None);
}

#[test]
fn newest_is_the_first_tag_in_zan_order_or_the_tip() {
    // v4.40.0-rc10 is newer than v4.40.0-rc2 in zan's order, and a tag
    // that is not a version comes after the versions.
    let mut repo = Repo::new()
        .tag("v4.40.0-rc2", &lean("v4.40.0-rc2"))
        .tag("v4.40.0-rc10", &lean("v4.40.0-rc10"))
        .tag("nightly", &lean("nightly-2026-01-01"))
        .tip(&lean("v4.41.0"));
    let found = newest(&batteries(&[]), &mut repo).unwrap();
    assert_eq!(
        found,
        Newest {
            rev: "v4.40.0-rc10".to_owned(),
            commit: "commit-v4.40.0-rc10".to_owned(),
            tag: true,
            toolchain: Some(tc("v4.40.0-rc10")),
        }
    );
    assert_eq!(repo.reads, ["commit-v4.40.0-rc10"]);

    let mut repo = Repo::new().tip(&lean("v4.41.0"));
    let found = newest(&batteries(&[]), &mut repo).unwrap();
    assert_eq!((found.rev.as_str(), found.tag), ("main", false));
    assert_eq!(found.toolchain, Some(tc("v4.41.0")));

    // A tag with no lean-toolchain.
    let mut repo = Repo::new().tag("v1.0.0", "");
    repo.path = "other".to_owned();
    let found = newest(&batteries(&[]), &mut repo).unwrap();
    assert_eq!(found.toolchain, None);

    let err = newest(&batteries(&[]), &mut Repo::new()).unwrap_err();
    assert!(
        matches!(err, SelectError::NoDefaultBranch { .. }),
        "{err:?}"
    );
}

fn pin_at(rev: &str, input_rev: Option<&str>) -> PinOf {
    PinOf {
        by: Origin::Manifest(zan_imports::Name::from_strs(["a"])),
        rev: rev.to_owned(),
        input_rev: input_rev.map(str::to_owned),
        url: URL.to_owned(),
        sub_dir: None,
    }
}

#[test]
fn a_branch_pin_admits_commits_that_are_not_older() {
    let mut repo = Repo::new()
        .tag("v1", &lean("v4.38.0"))
        .tip(&lean("v4.39.0"))
        .commit("old", &lean("v4.37.0"))
        .commit("same", &lean("v4.39.0"));
    let main = pin_at("commit-main", Some("main"));
    assert!(pin_fits(&mut repo, &pin_at("same", None), &main));
    assert!(pin_fits(&mut repo, &pin_at("commit-main", None), &main));
    assert!(!pin_fits(&mut repo, &pin_at("old", None), &main));
    assert!(!pin_fits(&mut repo, &pin_at("commit-v1", None), &main));
    // With no toolchain, zan cannot say that the commit is older.
    assert!(pin_fits(&mut repo, &pin_at("no-toolchain", None), &main));
    // No input revision is the default branch.
    assert!(pin_fits(
        &mut repo,
        &pin_at("same", None),
        &pin_at("commit-main", None)
    ));
    // A tag and a commit admit only themselves.
    let tag = pin_at("commit-v1", Some("v1"));
    assert!(!pin_fits(&mut repo, &pin_at("commit-main", None), &tag));
    let commit = pin_at("commit-v1", Some("commit-v1"));
    assert!(!pin_fits(&mut repo, &pin_at("commit-main", None), &commit));
    // Another repository does not fit.
    let mut other = pin_at("same", None);
    other.url = "https://example.com/other".to_owned();
    assert!(!pin_fits(&mut repo, &other, &main));
}

#[test]
fn a_rev_that_lasts_is_a_tag_of_the_commit_or_the_commit() {
    let mut repo = Repo::new()
        .tag("v1", &lean("v4.38.0"))
        .tip(&lean("v4.39.0"));
    let mut rev = |rev: &str, input: Option<&str>| lasting_rev(&mut repo, URL, rev, input);
    assert_eq!(rev("commit-v1", Some("v1")), "v1");
    // The tag moved after the manifest was written.
    assert_eq!(rev("old", Some("v1")), "old");
    // A branch moves.
    assert_eq!(rev("commit-main", Some("main")), "commit-main");
    assert_eq!(rev("commit-v1", None), "commit-v1");
}
