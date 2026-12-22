//! [`origins`] against [`resolve`]: the package whose manifest or whose
//! `require` gives an entry must be the one that `resolve` follows.
//!
//! The workspace requires `a` and `b`. Both require `c`. The manifest of
//! `a` pins `c` at `C1`, and the manifest of `b` pins it at `C2`. The tip
//! of `master` of `c` is `C3`, which a `require` of `c` gives.

use std::collections::BTreeMap;

use zan_imports::Name;
use zan_reservoir::{Package, Version};
use zan_resolver::origin::{Known, Origin, origins};
use zan_resolver::{
    ConfigLang, Input, InputVer, Location, Outcome, Ref, Refs, Require, RequireSource, Root,
    Source, SourceError, UpdateEpoch, resolve,
};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C1: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
const C2: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";
const C3: &str = "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3";
const TOOLCHAIN: &str = "leanprover/lean4:v4.37.0\n";

fn url(name: &str) -> String {
    format!("https://example.com/{name}")
}

fn name(text: &str) -> Name {
    Name::from_strs([text])
}

fn require(dep: &str) -> Require {
    Require {
        name: name(dep),
        scope: String::new(),
        version: InputVer::None,
        source: Some(RequireSource::Git {
            url: url(dep),
            rev: Some("master".to_owned()),
            sub_dir: None,
        }),
    }
}

/// A manifest of a package that pins `c` at `commit`.
fn manifest_with_c(package: &str, commit: &str) -> String {
    format!(
        r#"{{"version": "1.1.0",
 "packagesDir": ".lake/packages",
 "packages":
 [{{"url": "{}",
   "type": "git",
   "subDir": null,
   "scope": "",
   "rev": "{commit}",
   "name": "c",
   "manifestFile": "lake-manifest.json",
   "inputRev": "master",
   "inherited": false,
   "configFile": "lakefile.toml"}}],
 "name": "{package}",
 "lakeDir": ".lake"}}
"#,
        url("c")
    )
}

/// The remotes `a`, `b` and `c`.
struct World;

impl World {
    fn tip(url: &str) -> Option<&'static str> {
        [("a", A), ("b", B), ("c", C3)]
            .into_iter()
            .find(|(n, _)| self::url(n) == url)
            .map(|(_, tip)| tip)
    }

    fn file(at: &Location) -> Option<String> {
        match at {
            Location::Workspace(path) => match path.as_str() {
                "lakefile.toml" => Some(String::new()),
                "lean-toolchain" => Some(TOOLCHAIN.to_owned()),
                _ => None,
            },
            Location::Git { commit, path, .. } => match (commit.as_str(), path.as_str()) {
                (_, "lakefile.toml") => Some(String::new()),
                (_, "lean-toolchain") => Some(TOOLCHAIN.to_owned()),
                (A, "lake-manifest.json") => Some(manifest_with_c("a", C1)),
                (B, "lake-manifest.json") => Some(manifest_with_c("b", C2)),
                _ => None,
            },
        }
    }
}

impl Source for World {
    fn refs(&mut self, url: &str) -> Result<Refs, SourceError> {
        let tip = World::tip(url).unwrap_or(C3);
        Ok(Refs {
            head: Some("refs/heads/master".to_owned()),
            refs: vec![Ref {
                name: "refs/heads/master".to_owned(),
                oid: tip.to_owned(),
                peeled: None,
            }],
        })
    }

    fn commit(&mut self, url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        let known = if url == self::url("c") {
            [C1, C2, C3].contains(&oid)
        } else {
            World::tip(url) == Some(oid)
        };
        Ok(known.then(|| oid.to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        Ok(World::file(at).map(String::into_bytes))
    }

    fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
        let dir = match at {
            Location::Workspace(path) | Location::Git { path, .. } => path == ".",
        };
        Ok(dir || World::file(at).is_some())
    }

    fn requires(
        &mut self,
        _name: &Name,
        at: &Location,
        _lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        match at {
            Location::Git { url, .. } if *url == self::url("a") || *url == self::url("b") => {
                Ok(vec![require("c")])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn reservoir_package(
        &mut self,
        _scope: &str,
        _name: &str,
    ) -> Result<Option<Package>, SourceError> {
        Ok(None)
    }

    fn reservoir_versions(
        &mut self,
        _scope: &str,
        _name: &str,
    ) -> Result<Vec<Version>, SourceError> {
        Ok(Vec::new())
    }
}

/// What [`origins`] knows of `a`, `b` and `c` in [`World`].
fn known(package: &Name) -> Known {
    match package.to_string_unescaped().as_str() {
        "a" | "b" => Known {
            requires: vec![name("c")],
            pins: vec![name("c")],
        },
        _ => Known::default(),
    }
}

/// The commit of `c` that `resolve` writes, and the commit that the
/// origin of [`origins`] gives.
fn both(roots: &[&str], epoch: UpdateEpoch, update_toolchain: bool) -> (String, String) {
    let mut root = Root::new(name("root"));
    root.requires = roots.iter().map(|r| require(r)).collect();
    let input = Input {
        root,
        to_update: Vec::new(),
        keep_pins: false,
        update_toolchain,
        url_map: BTreeMap::new(),
        clones: BTreeMap::new(),
    };
    let mut events = Vec::new();
    let outcome = resolve(&input, epoch, &mut World, &mut events).unwrap();
    let Outcome::Done(resolution) = outcome else {
        panic!("no new toolchain: {outcome:?}");
    };
    let entry = resolution
        .manifest
        .packages
        .iter()
        .find(|e| e.name == name("c"))
        .unwrap();
    let zan_manifest::Source::Git { rev, .. } = &entry.source else {
        panic!("c is a Git package");
    };

    let root_requires: Vec<Name> = roots.iter().map(|r| name(r)).collect();
    let root_first = epoch.root_first() || update_toolchain;
    let found = origins(&name("root"), &root_requires, root_first, &mut |p| {
        Some(known(p))
    });
    let expected = match found.get(&name("c")).cloned().flatten() {
        Some(Origin::Manifest(m)) if m == name("a") => C1,
        Some(Origin::Manifest(m)) if m == name("b") => C2,
        Some(Origin::Require(_)) => C3,
        other => panic!("no origin for c: {other:?}"),
    };
    (rev.clone(), expected.to_owned())
}

#[test]
fn the_origin_is_the_manifest_that_resolve_follows() {
    let epochs = [
        UpdateEpoch::V4_32,
        UpdateEpoch::CopyPaths,
        UpdateEpoch::RootFirst,
        UpdateEpoch::LATEST,
    ];
    for roots in [["a", "b"], ["b", "a"]] {
        for epoch in epochs {
            for update_toolchain in [false, true] {
                let (resolved, origin) = both(&roots, epoch, update_toolchain);
                assert_eq!(
                    resolved, origin,
                    "{roots:?} {epoch:?} update_toolchain={update_toolchain}"
                );
            }
        }
    }
}

#[test]
fn the_last_require_of_the_root_goes_first() {
    // Lake takes the `require`s from the last to the first, so `b` sets
    // the pin when the root requires `a` and then `b`.
    let (resolved, _) = both(&["a", "b"], UpdateEpoch::LATEST, false);
    assert_eq!(resolved, C2);
    let (resolved, _) = both(&["b", "a"], UpdateEpoch::LATEST, false);
    assert_eq!(resolved, C1);
}

#[test]
fn old_lake_lets_a_manifest_pin_a_direct_dependency() {
    // Lake before v4.37 with `--keep-toolchain` reads the manifest of `a`
    // before it meets the `require` of `c` in the root.
    let (resolved, origin) = both(&["c", "a"], UpdateEpoch::CopyPaths, false);
    assert_eq!(resolved, C1);
    assert_eq!(origin, C1);
    // From v4.37 the `require`s of the root go first.
    let (resolved, origin) = both(&["c", "a"], UpdateEpoch::RootFirst, false);
    assert_eq!(resolved, C3);
    assert_eq!(origin, C3);
}

#[test]
fn a_package_that_is_not_known_hides_later_origins() {
    let mut known = |package: &Name| (package != &name("b")).then(Known::default);
    let found = origins(
        &name("root"),
        &[name("a"), name("b"), name("c")],
        true,
        &mut known,
    );
    // The root locks its three `require`s before it reads a manifest.
    assert_eq!(found[&name("a")], Some(Origin::Require(name("root"))));
    let mut known = |package: &Name| match package.to_string_unescaped().as_str() {
        "b" => None,
        "a" => Some(Known {
            requires: vec![name("d")],
            pins: Vec::new(),
        }),
        _ => Some(Known::default()),
    };
    let found = origins(&name("root"), &[name("a"), name("b")], true, &mut known);
    // `b` is read first and is not known, so its manifest could pin `d`.
    assert_eq!(found[&name("d")], None);
    assert_eq!(found[&name("b")], Some(Origin::Require(name("root"))));
}
