//! [`Input::keep_pins`] and a `require` from Reservoir: the URL comes from
//! the old entry with the same name and scope, and else from Reservoir.

use std::collections::BTreeMap;

use zan_errors::Code;
use zan_imports::Name;
use zan_reservoir::{GitSource, Package, Version};
use zan_resolver::{
    ConfigLang, Error, Input, InputVer, Location, Outcome, Ref, Refs, Require, Root, Source,
    SourceError, UpdateEpoch, resolve,
};

/// The URL in the old manifest.
const OLD_URL: &str = "https://example.com/old";
/// The URL that Reservoir gives.
const NEW_URL: &str = "https://example.com/new";
const V1: &str = "1111111111111111111111111111111111111111";
const V2: &str = "2222222222222222222222222222222222222222";

/// A workspace whose manifest pins `a` of the scope `org` at `v1`. Each
/// remote has the tag `v2`.
struct World {
    /// Reservoir answers.
    online: bool,
}

impl Source for World {
    fn refs(&mut self, _url: &str) -> Result<Refs, SourceError> {
        Ok(Refs {
            head: Some("refs/heads/main".to_owned()),
            refs: [("refs/heads/main", V1), ("refs/tags/v2", V2)]
                .map(|(name, oid)| Ref {
                    name: name.to_owned(),
                    oid: oid.to_owned(),
                    peeled: None,
                })
                .to_vec(),
        })
    }

    fn commit(&mut self, _url: &str, oid: &str) -> Result<Option<String>, SourceError> {
        Ok([V1, V2].contains(&oid).then(|| oid.to_owned()))
    }

    fn read(&mut self, at: &Location) -> Result<Option<Vec<u8>>, SourceError> {
        let text = match at {
            Location::Workspace(path) if path == "lake-manifest.json" => format!(
                r#"{{"version": "1.1.0", "name": "root", "lakeDir": ".lake",
                "packagesDir": ".lake/packages",
                "packages": [{{"type": "git", "name": "a", "scope": "org",
                  "url": "{OLD_URL}", "rev": "{V1}", "inputRev": "v1",
                  "subDir": "lib", "inherited": false,
                  "configFile": "lakefile.toml",
                  "manifestFile": "lake-manifest.json"}}]}}"#
            ),
            Location::Workspace(path) | Location::Git { path, .. }
                if path.ends_with("lakefile.toml") =>
            {
                String::new()
            }
            _ => return Ok(None),
        };
        Ok(Some(text.into_bytes()))
    }

    fn exists(&mut self, _at: &Location) -> Result<bool, SourceError> {
        Ok(true)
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
        if !self.online {
            return Err(SourceError::new(Code::RequestFailed, "no answer"));
        }
        Ok(Some(Package {
            name: name.to_owned(),
            full_name: format!("{scope}/{name}"),
            git: Some(GitSource {
                url: NEW_URL.to_owned(),
                github_url: None,
                default_branch: Some("main".to_owned()),
                sub_dir: None,
            }),
        }))
    }

    fn reservoir_versions(
        &mut self,
        _scope: &str,
        _name: &str,
    ) -> Result<Vec<Version>, SourceError> {
        Ok(Vec::new())
    }
}

/// The URL, the input revision and the `subDir` that the resolver writes
/// for `a`, when the root requires `a` of `scope` at `version`.
fn moved(
    scope: &str,
    version: InputVer,
    keep_pins: bool,
    online: bool,
) -> Result<(String, Option<String>, Option<String>), Error> {
    let a = Name::from_strs(["a"]);
    let mut root = Root::new(Name::from_strs(["root"]));
    "lakefile.toml".clone_into(&mut root.config_file);
    root.requires = vec![Require {
        name: a.clone(),
        scope: scope.to_owned(),
        version,
        source: None,
    }];
    let input = Input {
        root,
        to_update: vec![a],
        keep_pins,
        update_toolchain: false,
        url_map: BTreeMap::new(),
        clones: BTreeMap::new(),
    };
    let outcome = resolve(
        &input,
        UpdateEpoch::LATEST,
        &mut World { online },
        &mut Vec::new(),
    )?;
    let Outcome::Done(resolution) = outcome else {
        panic!("no new toolchain: {outcome:?}");
    };
    let [entry] = &resolution.manifest.packages[..] else {
        panic!("one package: {:?}", resolution.manifest.packages);
    };
    assert_eq!(entry.scope, scope);
    let zan_manifest::Source::Git {
        url,
        input_rev,
        sub_dir,
        ..
    } = &entry.source
    else {
        panic!("a is a Git package");
    };
    Ok((url.clone(), input_rev.clone(), sub_dir.clone()))
}

fn v2() -> InputVer {
    InputVer::Git("v2".to_owned())
}

#[test]
fn the_url_comes_from_the_old_entry_of_the_same_scope() {
    let from_old = (
        OLD_URL.to_owned(),
        Some("v2".to_owned()),
        Some("lib".to_owned()),
    );
    assert_eq!(moved("org", v2(), true, false).unwrap(), from_old);
    assert_eq!(moved("org", v2(), true, true).unwrap(), from_old);
}

#[test]
fn another_require_asks_reservoir() {
    let from_new = |rev: &str| (NEW_URL.to_owned(), Some(rev.to_owned()), None);
    // `lake update a` always asks Reservoir.
    assert_eq!(moved("org", v2(), false, true).unwrap(), from_new("v2"));
    // Another scope can be another package.
    assert_eq!(moved("fork", v2(), true, true).unwrap(), from_new("v2"));
    // The default branch comes from Reservoir.
    assert_eq!(
        moved("org", InputVer::None, true, true).unwrap(),
        from_new("main")
    );
    for (scope, version, keep_pins) in [
        ("org", v2(), false),
        ("fork", v2(), true),
        ("org", InputVer::None, true),
    ] {
        let error = moved(scope, version, keep_pins, false).unwrap_err();
        assert!(matches!(error, Error::ReservoirFailed { .. }), "{error}");
    }
}
