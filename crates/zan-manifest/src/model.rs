//! The manifest model and how Lake reads it from JSON.
//!
//! This file is a translation of `Manifest.fromJson?`,
//! `PackageEntry.fromJson?` and the derived `FromJson PackageEntryV6` in
//! `src/lake/Lake/Load/Manifest.lean`, and of the `FromJson` instances that
//! they use from `src/Lean/Data/Json/FromToJson/Basic.lean` and
//! `src/lake/Lake/Util/JsonObject.lean`, from Lean 4 (Copyright (c) 2022 Mac
//! Malone, Gabriel Ebner, 2024 Mac Malone, 2022 Microsoft Corporation,
//! Apache-2.0). The checks are made in the same order as in Lake, so the
//! first error is the error that Lake gives.

use std::collections::BTreeMap;

use zan_imports::Name;

use crate::Error;
use crate::json::Value;
use crate::version::Version;

/// The default `lakeDir`.
pub const DEFAULT_LAKE_DIR: &str = ".lake";

/// The `configFile` of an entry that has none. Lake finds the file with
/// each extension that it knows.
pub const DEFAULT_CONFIG_FILE: &str = "lakefile";

/// The `manifestFile` of an entry that has none.
pub const DEFAULT_MANIFEST_FILE: &str = "lake-manifest.json";

/// The file whose entries replace those of the manifest when Lake loads the
/// workspace, relative to the root of the workspace. It has the form of a
/// manifest with only a version and packages.
pub const OVERRIDES_FILE: &str = ".lake/package-overrides.json";

/// The contents of `lake-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The schema version in the file. A whole number `n` is `0.n.0`.
    pub version: Version,
    /// The name of the root package, or the anonymous name if the file has
    /// none.
    pub name: Name,
    /// The directory of Lake's output, relative to the package.
    pub lake_dir: String,
    /// The directory of the dependencies, relative to the package.
    pub packages_dir: Option<String>,
    /// The toolchain of the root package wins over those of the
    /// dependencies.
    pub fixed_toolchain: bool,
    /// The dependencies.
    pub packages: Vec<PackageEntry>,
}

impl Manifest {
    /// The manifest with the entries of `overrides`, which is the contents
    /// of [`OVERRIDES_FILE`]: an entry replaces the one with the same name,
    /// and the last one with a name counts. `None` if this changes nothing.
    ///
    /// Lake also takes an entry that the manifest does not have. That
    /// counts only if a lakefile names the package, and then the manifest is
    /// out of date, so this ignores such an entry.
    pub fn with_overrides(&self, overrides: &Manifest) -> Option<Manifest> {
        let mut changed = false;
        let packages = self
            .packages
            .iter()
            .map(|entry| {
                let over = overrides.packages.iter().rfind(|o| o.name == entry.name);
                match over {
                    Some(over) if over != entry => {
                        changed = true;
                        over.clone()
                    }
                    _ => entry.clone(),
                }
            })
            .collect();
        changed.then(|| Manifest {
            packages,
            ..self.clone()
        })
    }
}

/// A dependency in the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEntry {
    /// The name of the package.
    pub name: Name,
    /// The Reservoir scope, or an empty string.
    pub scope: String,
    /// The package is a dependency of a dependency, not of the root.
    pub inherited: bool,
    /// The Lake configuration file, relative to the package directory.
    pub config_file: String,
    /// The manifest of the package, relative to the package directory.
    pub manifest_file: Option<String>,
    /// Where the package comes from.
    pub source: Source,
}

/// Where a dependency comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A directory on this computer.
    Path {
        /// The directory, relative to the package that has the manifest.
        dir: String,
        /// Lake copies the directory instead of using it in place.
        copy: bool,
    },
    /// A git repository.
    Git {
        /// The URL of the repository.
        url: String,
        /// The commit.
        rev: String,
        /// The branch, tag or commit that the lakefile asks for.
        input_rev: Option<String>,
        /// The directory of the package in the repository.
        sub_dir: Option<String>,
    },
}

pub(crate) type Object = BTreeMap<String, Value>;
type Decoded<T> = Result<T, String>;

/// A type that a JSON value decodes to, as `FromJson` of Lean.
trait FromJson: Sized {
    fn from_json(value: &Value) -> Decoded<Self>;
}

impl FromJson for bool {
    fn from_json(value: &Value) -> Decoded<Self> {
        match value {
            Value::Bool(b) => Ok(*b),
            _ => Err("Bool expected".to_owned()),
        }
    }
}

impl FromJson for String {
    fn from_json(value: &Value) -> Decoded<Self> {
        match value {
            Value::String(s) => Ok(s.clone()),
            _ => Err("String expected".to_owned()),
        }
    }
}

impl FromJson for Name {
    /// `Name.fromJson?`.
    fn from_json(value: &Value) -> Decoded<Self> {
        let text = String::from_json(value)?;
        Name::from_json_str(&text)
            .ok_or_else(|| format!("expected a `Name`, got '{}'", value.render()))
    }
}

impl FromJson for Option<String> {
    /// `Option.fromJson?`: `null` is `none`.
    fn from_json(value: &Value) -> Decoded<Self> {
        match value {
            Value::Null => Ok(None),
            value => String::from_json(value).map(Some),
        }
    }
}

fn object(value: &Value) -> Decoded<&Object> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("object expected".to_owned()),
    }
}

/// `JsonObject.get`.
fn get<T: FromJson>(obj: &Object, prop: &str) -> Decoded<T> {
    let value = obj
        .get(prop)
        .ok_or_else(|| format!("property not found: {prop}"))?;
    T::from_json(value).map_err(|e| format!("{prop}: {e}"))
}

/// `JsonObject.get?`. Lake reads `null` as a missing property.
fn get_opt<T: FromJson>(obj: &Object, prop: &str) -> Decoded<Option<T>> {
    match obj.get(prop) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => T::from_json(value)
            .map(Some)
            .map_err(|e| format!("{prop}: {e}")),
    }
}

/// `JsonObject.getD`.
fn get_or<T: FromJson>(obj: &Object, prop: &str, default: impl FnOnce() -> T) -> Decoded<T> {
    Ok(get_opt(obj, prop)?.unwrap_or_else(default))
}

/// `Array.fromJson?`.
fn array(value: &Value) -> Decoded<&[Value]> {
    match value {
        Value::Array(items) => Ok(items),
        other => Err(format!("expected JSON array, got '{}'", other.render())),
    }
}

/// `Manifest.fromJson?`.
pub(crate) fn decode(value: &Value) -> Result<Manifest, Error> {
    let invalid = |message| Error::Invalid {
        message,
        version: false,
    };
    let obj = object(value).map_err(invalid)?;
    let version = version(obj).map_err(|message| Error::Invalid {
        message,
        version: true,
    })?;
    decode_fields(obj, version).map_err(invalid)
}

fn decode_fields(obj: &Object, version: Version) -> Decoded<Manifest> {
    let fixed_toolchain = get_or(obj, "fixedToolchain", || false)?;
    let name = get_or(obj, "name", Name::anonymous)?;
    let lake_dir = get_or(obj, "lakeDir", || DEFAULT_LAKE_DIR.to_owned())?;
    let packages_dir = get_opt(obj, "packagesDir")?;
    let packages = match obj.get("packages") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => {
            let v6 = version.core() < (0, 7, 0);
            let items = array(value).map_err(|e| format!("packages: {e}"))?;
            items
                .iter()
                .map(|item| if v6 { entry_v6(item) } else { entry(item) })
                .collect::<Decoded<_>>()
                .map_err(|e| format!("packages: {e}"))?
        }
    };
    Ok(Manifest {
        version,
        name,
        lake_dir,
        packages_dir,
        fixed_toolchain,
        packages,
    })
}

/// `getVersion`.
pub(crate) fn version(obj: &Object) -> Decoded<Version> {
    let value = match obj.get("version") {
        Some(value) => value,
        None => obj
            .get("schemaVersion")
            .ok_or("property not found: schemaVersion")?,
    };
    let nat = match value {
        Value::Number(n) => n.as_nat(),
        _ => None,
    };
    let version = match (value, nat) {
        (_, Some(minor)) => Version::new(0, minor, 0),
        (Value::String(s), _) => Version::parse(s)?,
        (other, None) => {
            return Err(format!(
                "invalid version '{}'; you may need to update your 'lean-toolchain'",
                other.render()
            ));
        }
    };
    // Lake compares and prints the version without its suffix.
    let core = Version::new(version.major, version.minor, version.patch);
    if version.major > 1 {
        Err(format!(
            "schema version '{core}' is of a higher major version than this Lake's '{}'; \
             you may need to update your 'lean-toolchain'",
            Version::LAKE
        ))
    } else if core < Version::new(0, 5, 0) {
        Err(format!("incompatible manifest version '{core}'"))
    } else {
        Ok(version)
    }
}

/// `PackageEntry.fromJson?`, for version `0.7.0` and later.
fn entry(value: &Value) -> Decoded<PackageEntry> {
    let obj = object(value).map_err(|e| format!("package entry: {e}"))?;
    let name: Name = get(obj, "name").map_err(|e| format!("package entry: {e}"))?;
    let scope = get_or(obj, "scope", String::new)?;
    entry_rest(obj, name.clone(), scope).map_err(|e| format!("package entry '{name}': {e}"))
}

fn entry_rest(obj: &Object, name: Name, scope: String) -> Decoded<PackageEntry> {
    let kind: String = get(obj, "type")?;
    let inherited = get(obj, "inherited")?;
    let config_file = get_or(obj, "configFile", || DEFAULT_CONFIG_FILE.to_owned())?;
    let manifest_file = get_or(obj, "manifestFile", || DEFAULT_MANIFEST_FILE.to_owned())?;
    let source = match kind.as_str() {
        "path" => Source::Path {
            dir: get(obj, "dir")?,
            copy: get_or(obj, "copy", || false)?,
        },
        "git" => Source::Git {
            url: get(obj, "url")?,
            rev: get(obj, "rev")?,
            input_rev: get_opt(obj, "inputRev")?,
            sub_dir: get_opt(obj, "subDir")?,
        },
        _ => return Err(format!("unknown package entry type '{kind}'")),
    };
    Ok(PackageEntry {
        name,
        scope,
        inherited,
        config_file,
        manifest_file: Some(manifest_file),
        source,
    })
}

/// The derived `FromJson PackageEntryV6`, then `PackageEntry.ofV6`, for
/// versions `0.5.0` and `0.6.0`.
fn entry_v6(value: &Value) -> Decoded<PackageEntry> {
    // `Json.getTag?`: a string, or the key of an object with one key.
    let tag = match value {
        Value::String(s) => s.as_str(),
        Value::Object(map) if map.len() == 1 => map.keys().next().map_or("", String::as_str),
        _ => return Err("no inductive tag found".to_owned()),
    };
    let fields: &[&str] = match tag {
        "path" => &["name", "opts", "inherited", "dir"],
        "git" => &[
            "name",
            "opts",
            "inherited",
            "url",
            "rev",
            "inputRev?",
            "subDir?",
        ],
        _ => return Err("no inductive constructor matched".to_owned()),
    };
    // `Json.parseCtorFields`: find each field first, then decode them.
    let payload = object(value)?
        .get(tag)
        .ok_or_else(|| format!("property not found: {tag}"))?;
    let payload = object(payload)?;
    let values = fields
        .iter()
        .map(|field| {
            payload
                .get(*field)
                .ok_or_else(|| format!("property not found: {field}"))
        })
        .collect::<Decoded<Vec<&Value>>>()?;
    let name = Name::from_json(values[0])?;
    name_map(values[1])?;
    let inherited = bool::from_json(values[2])?;
    let source = if tag == "path" {
        Source::Path {
            dir: String::from_json(values[3])?,
            copy: false,
        }
    } else {
        Source::Git {
            url: String::from_json(values[3])?,
            rev: String::from_json(values[4])?,
            input_rev: Option::from_json(values[5])?,
            sub_dir: Option::from_json(values[6])?,
        }
    };
    Ok(PackageEntry {
        name,
        scope: String::new(),
        inherited,
        config_file: DEFAULT_CONFIG_FILE.to_owned(),
        manifest_file: None,
        source,
    })
}

/// `NameMap.fromJson?` for `NameMap String`. Lake drops the value, so only
/// the checks are made.
fn name_map(value: &Value) -> Decoded<()> {
    let Value::Object(map) = value else {
        return Err(format!("expected a `NameMap`, got '{}'", value.render()));
    };
    for (key, value) in map {
        if Name::from_json_str(key).is_none() {
            return Err(format!("expected a `Name`, got '{key}'"));
        }
        String::from_json(value)?;
    }
    Ok(())
}
