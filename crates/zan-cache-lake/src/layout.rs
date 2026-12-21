//! The files of the Lake cache directory.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use zan_fs::AtomicOptions;
use zan_hash::Hash;
use zan_manifest::json::Value;

use crate::descr::ArtifactDescr;
use crate::error::Error;
use crate::map::CacheMap;
use crate::service::Scope;

/// The Lake cache directory: `LAKE_CACHE_DIR`, or `lake-v1` in the cache of
/// zan when zan runs Lake.
///
/// ```text
/// artifacts/<hash>.<ext>                 the artifacts
/// outputs/<package>/<inputHash>.json     the outputs of one build step
/// revisions/<package>/<rev>.jsonl        the mappings file of a revision
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LakeCache {
    dir: PathBuf,
}

impl LakeCache {
    /// The Lake cache at `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The `artifacts` directory.
    pub fn artifacts_dir(&self) -> PathBuf {
        self.dir.join("artifacts")
    }

    /// The path of an artifact.
    pub fn artifact_path(&self, descr: &ArtifactDescr) -> PathBuf {
        self.artifacts_dir().join(descr.file_name())
    }

    /// The outputs file of an input hash. `package` is the name of the
    /// package, as Lake's `cacheScope`.
    pub fn outputs_path(&self, package: &str, input: Hash) -> Result<PathBuf, Error> {
        check_segment("package name", package)?;
        Ok(self
            .dir
            .join("outputs")
            .join(package)
            .join(format!("{input}.json")))
    }

    /// The mappings file of a Git revision.
    pub fn revision_path(&self, package: &str, rev: &str) -> Result<PathBuf, Error> {
        check_segment("package name", package)?;
        check_segment("revision", rev)?;
        Ok(self
            .dir
            .join("revisions")
            .join(package)
            .join(format!("{rev}.jsonl")))
    }

    /// Write one outputs file for each mapping, as Lake's `Cache.writeMap`
    /// does. An existing file is replaced. Returns the number of files.
    ///
    /// `service` and `scope` say where the outputs came from. Lake reads
    /// them when it downloads a missing artifact during a build.
    pub fn write_outputs(
        &self,
        package: &str,
        map: &CacheMap,
        service: Option<&str>,
        scope: &Scope,
        schema: &str,
    ) -> Result<usize, Error> {
        let mut count = 0;
        // These files are easy to make again, so zan does not sync each one.
        let options = AtomicOptions::new().sync(false).sync_dir(false);
        for (input, data) in map.iter() {
            let path = self.outputs_path(package, input)?;
            if count == 0 {
                let parent = path.parent().unwrap_or(&self.dir);
                fs::create_dir_all(parent).map_err(Error::io("create directory", parent))?;
            }
            let text = outputs_json(data, service, scope, schema);
            let mut file = options.create(&path)?;
            file.write_all(text.as_bytes())
                .map_err(Error::io("write", &path))?;
            file.commit()?;
            count += 1;
        }
        Ok(count)
    }
}

impl LakeCache {
    /// The text of an outputs file: Lake's `CacheOutput` as `Json.pretty`
    /// prints it.
    ///
    /// ```
    /// use zan_cache_lake::{LakeCache, Scope};
    /// use zan_manifest::json::Value;
    ///
    /// assert_eq!(
    ///     LakeCache::outputs_json(&Value::Null, Some("m"), &Scope::None, "2026-02-25"),
    ///     r#"{"service": "m", "scope": false, "schemaVersion": "2026-02-25", "data": null}"#
    /// );
    /// ```
    pub fn outputs_json(
        data: &Value,
        service: Option<&str>,
        scope: &Scope,
        schema: &str,
    ) -> String {
        outputs_json(data, service, scope, schema)
    }
}

fn outputs_json(data: &Value, service: Option<&str>, scope: &Scope, schema: &str) -> String {
    let mut object = BTreeMap::new();
    object.insert("schemaVersion".to_owned(), Value::String(schema.to_owned()));
    object.insert(
        "service".to_owned(),
        service.map_or(Value::Null, |s| Value::String(s.to_owned())),
    );
    let key = if matches!(scope, Scope::Repo(_)) {
        "repo"
    } else {
        "scope"
    };
    object.insert(key.to_owned(), scope.to_json());
    object.insert("data".to_owned(), data.clone());
    Value::Object(object).pretty(80)
}

/// Refuse a name that would leave its directory.
fn check_segment(what: &'static str, name: &str) -> Result<(), Error> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return Err(Error::UnsafeName {
            what,
            name: name.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_manifest::json::parse;

    #[test]
    fn outputs_file_matches_lake() {
        let data = parse(
            r#"{"rs":"ffee2d6bae5b8f68.ir.sig","r":"f39d5d512d6ab986.ir",
            "o":["267c41449060bef5.olean","6b11c0933e3e6b1d.olean.server",
            "cd0fd9ec32e080a6.olean.private"],"m":true,"i":"5aee8a6f7ee06170.ilean",
            "c":"a89cfe1390aaae25.c"}"#,
        )
        .unwrap();
        let text = outputs_json(
            &data,
            Some("reservoir"),
            &Scope::Repo("o/r".into()),
            "2026-02-25",
        );
        assert_eq!(
            text,
            r#"{"service": "reservoir",
 "schemaVersion": "2026-02-25",
 "repo": "o/r",
 "data":
 {"rs": "ffee2d6bae5b8f68.ir.sig",
  "r": "f39d5d512d6ab986.ir",
  "o":
  ["267c41449060bef5.olean",
   "6b11c0933e3e6b1d.olean.server",
   "cd0fd9ec32e080a6.olean.private"],
  "m": true,
  "i": "5aee8a6f7ee06170.ilean",
  "c": "a89cfe1390aaae25.c"}}"#
        );
        let none = outputs_json(&Value::Null, None, &Scope::None, "2026-02-25");
        assert_eq!(
            none,
            r#"{"service": null, "scope": false, "schemaVersion": "2026-02-25", "data": null}"#
        );
    }

    #[test]
    fn paths_refuse_unsafe_names() {
        let cache = LakeCache::new("/c");
        assert_eq!(
            cache.revision_path("batteries", "abc").unwrap(),
            Path::new("/c/revisions/batteries/abc.jsonl")
        );
        assert_eq!(
            cache.outputs_path("batteries", Hash(1)).unwrap(),
            Path::new("/c/outputs/batteries/0000000000000001.json")
        );
        for bad in ["", ".", "..", "a/b", "a\\b"] {
            assert!(cache.revision_path(bad, "abc").is_err(), "{bad}");
            assert!(cache.revision_path("p", bad).is_err(), "{bad}");
        }
    }
}
