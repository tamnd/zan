//! Where Lake's order of versions and zan's order disagree, the resolver
//! follows Lake and adds a note (spec 8.4.6).
//!
//! Lake compares the suffixes of release candidates as text, so it puts
//! `v4.40.0-rc10` before `v4.40.0-rc2`.

use std::collections::BTreeMap;

use zan_imports::Name;
use zan_reservoir::{GitSource, Package, Version};
use zan_resolver::{
    ConfigLang, Event, Input, InputVer, Level, Location, Outcome, Ref, Refs, Require,
    RequireSource, Root, Source, SourceError, UpdateEpoch, resolve,
};

const URL: &str = "https://example.com/dep";
const RC2: &str = "2222222222222222222222222222222222222222";
const RC10: &str = "1010101010101010101010101010101010101010";

/// A workspace with `lean-toolchain` at v4.40.0-rc2, and one remote. The
/// tip of `master` is the commit `RC10`, with `lean-toolchain` at
/// v4.40.0-rc10. The commit `RC2` has v4.40.0-rc2.
struct Table;

impl Table {
    fn file(at: &Location) -> Option<String> {
        let toolchain = |tag: &str| format!("leanprover/lean4:{tag}\n");
        match at {
            Location::Workspace(path) => match path.as_str() {
                "lakefile.toml" => Some(String::new()),
                "lean-toolchain" => Some(toolchain("v4.40.0-rc2")),
                _ => None,
            },
            Location::Git { commit, path, .. } => match path.as_str() {
                "lakefile.toml" => Some(String::new()),
                "lean-toolchain" if commit == RC10 => Some(toolchain("v4.40.0-rc10")),
                "lean-toolchain" if commit == RC2 => Some(toolchain("v4.40.0-rc2")),
                _ => None,
            },
        }
    }
}

impl Source for Table {
    fn refs(&mut self, _url: &str) -> Result<Refs, SourceError> {
        Ok(Refs {
            head: Some("refs/heads/master".to_owned()),
            refs: vec![Ref {
                name: "refs/heads/master".to_owned(),
                oid: RC10.to_owned(),
                peeled: None,
            }],
        })
    }

    fn commit(&mut self, _url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        Ok([RC2, RC10].contains(&oid).then(|| oid.to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        Ok(Table::file(at).map(String::into_bytes))
    }

    fn exists(&mut self, at: &Location) -> Result<bool, SourceError> {
        let dir = match at {
            Location::Workspace(path) | Location::Git { path, .. } => path == ".",
        };
        Ok(dir || Table::file(at).is_some())
    }

    fn requires(
        &mut self,
        _name: &Name,
        _at: &Location,
        _lang: ConfigLang,
    ) -> Result<Vec<Require>, SourceError> {
        Ok(Vec::new())
    }

    fn reservoir_package(
        &mut self,
        scope: &str,
        name: &str,
    ) -> Result<Option<Package>, SourceError> {
        Ok(Some(Package {
            name: name.to_owned(),
            full_name: format!("{scope}/{name}"),
            git: Some(GitSource {
                url: URL.to_owned(),
                github_url: None,
                default_branch: Some("master".to_owned()),
                sub_dir: None,
            }),
        }))
    }

    fn reservoir_versions(
        &mut self,
        _scope: &str,
        _name: &str,
    ) -> Result<Vec<Version>, SourceError> {
        let version = |version: &str, revision: &str| Version {
            version: version.to_owned(),
            revision: revision.to_owned(),
            tag: None,
            toolchain: None,
            date: None,
        };
        // Newest first, in zan's order.
        Ok(vec![
            version("4.40.0-rc10", RC10),
            version("4.40.0-rc2", RC2),
        ])
    }
}

fn input(dep: Require, update_toolchain: bool) -> Input {
    let mut root = Root::new(Name::from_strs(["root"]));
    "lakefile.toml".clone_into(&mut root.config_file);
    root.requires = vec![dep];
    Input {
        root,
        to_update: Vec::new(),
        keep_pins: false,
        update_toolchain,
        url_map: BTreeMap::new(),
        clones: BTreeMap::new(),
    }
}

/// The steps and the events of a run.
fn run(input: &Input) -> (Outcome, Vec<Event>) {
    let mut events = Vec::new();
    let outcome = resolve(input, UpdateEpoch::LATEST, &mut Table, &mut events).unwrap();
    (outcome, events)
}

fn notes(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.level() == Level::Note)
        .map(ToString::to_string)
        .collect()
}

const NOTE: &str = "Lake orders v4.40.0-rc10 before v4.40.0-rc2; zan followed Lake";

#[test]
fn the_toolchain_step_follows_lake() {
    let dep = Require {
        name: Name::from_strs(["dep"]),
        scope: String::new(),
        version: InputVer::None,
        source: Some(RequireSource::Git {
            url: URL.to_owned(),
            rev: None,
            sub_dir: None,
        }),
    };
    // In zan's order the dependency needs a newer toolchain. Lake keeps
    // the toolchain of the root.
    let (outcome, events) = run(&input(dep, true));
    assert!(matches!(outcome, Outcome::Done(_)), "{outcome:?}");
    assert_eq!(notes(&events), [NOTE]);
}

#[test]
fn a_version_range_follows_lake() {
    let dep = Require {
        name: Name::from_strs(["dep"]),
        scope: "acme".to_owned(),
        version: InputVer::parse(">=4.40.0-rc2").unwrap(),
        source: None,
    };
    // zan would take 4.40.0-rc10. Lake reads it as older than the range,
    // so it takes 4.40.0-rc2.
    let (outcome, events) = run(&input(dep, false));
    let Outcome::Done(resolution) = outcome else {
        panic!("no restart without a toolchain update");
    };
    assert!(resolution.text.contains(RC2), "{}", resolution.text);
    // Reservoir versions have no `v`.
    assert_eq!(
        notes(&events),
        ["Lake orders 4.40.0-rc10 before 4.40.0-rc2; zan followed Lake"]
    );
}
