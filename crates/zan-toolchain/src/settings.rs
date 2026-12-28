//! The toolchain settings in the files of zan and elan.
//!
//! zan reads four values: its default toolchain (`[toolchain] default` in
//! `$ZAN_CONFIG_DIR/zan.toml`), its directory overrides
//! (`$ZAN_CONFIG_DIR/overrides.toml`), and the same two values in elan's
//! `settings.toml`. zan writes its own files and keeps their comments and
//! layout. The commands of zan never write the file of elan. Only the elan
//! proxy writes it, in [`crate::elan::settings`].

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::{Dirs, Error};

/// The user settings file of zan, in `$ZAN_CONFIG_DIR`.
pub const ZAN_TOML: &str = "zan.toml";

/// The directory overrides of zan, in `$ZAN_CONFIG_DIR`.
pub const OVERRIDES_TOML: &str = "overrides.toml";

/// The first lines of a new `overrides.toml`.
const OVERRIDES_HEADER: &str = "\
# Toolchain overrides for directories. A key is a directory and a value is
# a toolchain. `zan toolchain pin --override` changes this file.
";

/// A key of `zan.toml`.
#[derive(Debug, Clone, Copy)]
pub struct Key {
    /// The name, with the table before it, such as `test.drivers`.
    pub name: &'static str,
    /// An example of a line with the key, and its table.
    pub example: &'static str,
    /// The `zan.toml` files that can have the key.
    pub files: &'static [ZanToml],
    /// What the key does, for the reference on the website.
    pub help: &'static str,
}

/// One of the two `zan.toml` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZanToml {
    /// The file next to the lakefile of a project.
    Project,
    /// The file in `$ZAN_CONFIG_DIR`.
    User,
}

/// All keys of `zan.toml`.
pub const KEYS: &[Key] = &[
    Key {
        name: "allow-build",
        example: "allow-build = [\"mathlib\"]",
        files: &[ZanToml::Project, ZanToml::User],
        help: "The libraries that a build can compile when their build files are not in the Mathlib download. `[\"all\"]` means every library. The key in a project replaces the one in your settings folder.",
    },
    Key {
        name: "test.drivers",
        example: "[test]\ndrivers = [\"MoreTests\"]",
        files: &[ZanToml::Project],
        help: "The test drivers that `zan test` runs after the one in the lakefile. Write `PKG/NAME` for a driver of another package.",
    },
    Key {
        name: "toolchain.default",
        example: "[toolchain]\ndefault = \"leanprover/lean4:stable\"",
        files: &[ZanToml::User],
        help: "The version of Lean for folders that do not name one. `zan toolchain default` writes this key.",
    },
];

/// The keys in the `zan.toml` file `path` that zan does not read there,
/// with the table before each name. A file that is missing or not valid
/// TOML gives none: the code that reads the file reports it.
pub fn unknown_keys(path: &Path, file: ZanToml) -> Vec<String> {
    let Ok(Some(doc)) = read(path) else {
        return Vec::new();
    };
    let known = |name: &str| {
        KEYS.iter()
            .any(|key| key.name == name && key.files.contains(&file))
    };
    let mut unknown = Vec::new();
    for (name, item) in doc.iter() {
        let prefix = format!("{name}.");
        let is_table = KEYS.iter().any(|key| key.name.starts_with(&prefix));
        match item.as_table_like() {
            Some(table) if is_table => {
                let names = table.iter().map(|(key, _)| format!("{prefix}{key}"));
                unknown.extend(names.filter(|name| !known(name)));
            }
            _ if known(name) => {}
            _ => unknown.push(name.to_owned()),
        }
    }
    unknown
}

/// Which tool owns a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The setting is in a file of zan.
    Zan,
    /// The setting is in elan's `settings.toml`.
    Elan,
}

/// The toolchain settings of zan and elan, read one time per command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// `[toolchain] default` in zan's `zan.toml`.
    pub zan_default: Option<String>,
    /// The overrides in zan's `overrides.toml`, by directory.
    pub zan_overrides: BTreeMap<String, String>,
    /// `default_toolchain` in elan's `settings.toml`.
    pub elan_default: Option<String>,
    /// `[overrides]` in elan's `settings.toml`, by directory.
    pub elan_overrides: BTreeMap<String, String>,
}

impl Settings {
    /// Read the settings files. A file that does not exist has no settings.
    pub fn load(dirs: &Dirs) -> Result<Self, Error> {
        let mut settings = Self::default();
        let zan_toml = dirs.config.join(ZAN_TOML);
        if let Some(doc) = read(&zan_toml)? {
            settings.zan_default = optional_string(&zan_toml, &doc, &["toolchain", "default"])?;
        }
        let overrides = dirs.config.join(OVERRIDES_TOML);
        if let Some(doc) = read(&overrides)? {
            settings.zan_overrides = string_table(&overrides, &doc, "overrides")?;
        }
        // As elan, zan stops at a file that elan cannot read: a missing or
        // unknown `version`, or an override that is not a valid name.
        if let Some(path) = dirs.elan_settings()
            && let Some(elan) = crate::elan::settings::ElanSettings::read(&path)?
        {
            settings.elan_default = elan.default_toolchain;
            settings.elan_overrides = elan.overrides;
        }
        Ok(settings)
    }

    /// The default toolchain and the tool that set it. zan's default comes
    /// first.
    pub fn default_toolchain(&self) -> Option<(&str, Owner)> {
        match (&self.zan_default, &self.elan_default) {
            (Some(name), _) => Some((name, Owner::Zan)),
            (None, Some(name)) => Some((name, Owner::Elan)),
            (None, None) => None,
        }
    }

    /// The override for a directory key and the tool that set it. zan's
    /// override comes first.
    pub fn directory_override(&self, key: &str) -> Option<(&str, Owner)> {
        if let Some(name) = self.zan_overrides.get(key) {
            return Some((name, Owner::Zan));
        }
        self.elan_overrides
            .get(key)
            .map(|name| (name.as_str(), Owner::Elan))
    }
}

/// Set `[toolchain] default` in zan's `zan.toml`, or remove it if `name` is
/// `None`. The other content of the file does not change.
pub fn set_default(dirs: &Dirs, name: Option<&str>) -> Result<(), Error> {
    let path = dirs.config.join(ZAN_TOML);
    let mut doc = read(&path)?.unwrap_or_default();
    match name {
        Some(name) => {
            let toolchain = doc
                .entry("toolchain")
                .or_insert_with(|| Item::Table(Table::new()));
            let Some(table) = toolchain.as_table_like_mut() else {
                return Err(invalid(&path, "`toolchain` is not a table"));
            };
            table.insert("default", toml_edit::value(name));
        }
        None => {
            if let Some(table) = doc.get_mut("toolchain").and_then(Item::as_table_like_mut) {
                table.remove("default");
            }
        }
    }
    write(&path, &doc.to_string())
}

/// Set the override of zan for a directory key, or remove it if `name` is
/// `None`. Gives the old value.
pub fn set_override(dirs: &Dirs, key: &str, name: Option<&str>) -> Result<Option<String>, Error> {
    let path = dirs.config.join(OVERRIDES_TOML);
    let mut doc = match read(&path)? {
        Some(doc) => doc,
        None if name.is_none() => return Ok(None),
        // The header is the prefix of the table. As a comment at the end of
        // an empty document, it would come after the table.
        None => format!("{OVERRIDES_HEADER}\n[overrides]\n")
            .parse::<DocumentMut>()
            .expect("the header is valid TOML"),
    };
    let overrides = doc
        .entry("overrides")
        .or_insert_with(|| Item::Table(Table::new()));
    let Some(table) = overrides.as_table_like_mut() else {
        return Err(invalid(&path, "`overrides` is not a table"));
    };
    let old = match name {
        Some(name) => table.insert(key, toml_edit::value(name)),
        None => table.remove(key),
    };
    let old = old.and_then(|item| item.as_str().map(str::to_owned));
    write(&path, &doc.to_string())?;
    Ok(old)
}

/// Read and parse a TOML file. A missing file gives `None`.
fn read(path: &Path) -> Result<Option<DocumentMut>, Error> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            return Err(invalid(path, "the file is not UTF-8"));
        }
        Err(e) => return Err(Error::io("read", path)(e)),
    };
    text.parse::<DocumentMut>()
        .map(Some)
        .map_err(|e| invalid(path, e.message()))
}

fn write(path: &Path, text: &str) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
    }
    zan_fs::write_atomic(path, text.as_bytes())?;
    Ok(())
}

/// The string at a path of keys. A missing key gives `None`, and a value of
/// another type is an error.
fn optional_string(file: &Path, doc: &DocumentMut, keys: &[&str]) -> Result<Option<String>, Error> {
    let mut item = doc.as_item();
    for key in keys {
        let Some(table) = item.as_table_like() else {
            return Err(invalid(file, format!("`{}` is not a table", keys[0])));
        };
        match table.get(key) {
            Some(next) => item = next,
            None => return Ok(None),
        }
    }
    match item.as_str() {
        Some(s) => Ok(Some(s.to_owned())),
        None => Err(invalid(
            file,
            format!("`{}` is not a string", keys.join(".")),
        )),
    }
}

/// The string values of a table. As in elan, values of other types are
/// skipped.
fn string_table(
    file: &Path,
    doc: &DocumentMut,
    key: &str,
) -> Result<BTreeMap<String, String>, Error> {
    let Some(item) = doc.get(key) else {
        return Ok(BTreeMap::new());
    };
    let Some(table) = item.as_table_like() else {
        return Err(invalid(file, format!("`{key}` is not a table")));
    };
    Ok(strings(table))
}

fn strings(table: &dyn TableLike) -> BTreeMap<String, String> {
    table
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|v| (k.to_owned(), v.to_owned())))
        .collect()
}

/// The strings of the array at the top-level key `key` of the TOML file
/// `path`, such as `allow-build` in a `zan.toml`. A missing file or key
/// gives `None`. A value that is not an array of strings is an error.
pub fn string_array(path: &Path, key: &str) -> Result<Option<Vec<String>>, Error> {
    let Some(doc) = read(path)? else {
        return Ok(None);
    };
    doc.get(key)
        .map(|item| strings_of(path, key, item))
        .transpose()
}

/// The strings of the array `key` in the table `[table]` of the TOML file
/// `path`, such as `drivers` in `[test]` of a `zan.toml`. A missing file,
/// table or key gives `None`. A value that is not an array of strings is
/// an error, and so is another key in the table: a typo must not look as
/// if it works.
pub fn table_array(path: &Path, table: &str, key: &str) -> Result<Option<Vec<String>>, Error> {
    let Some(doc) = read(path)? else {
        return Ok(None);
    };
    let Some(item) = doc.get(table) else {
        return Ok(None);
    };
    let Some(entries) = item.as_table_like() else {
        return Err(invalid(path, format!("`{table}` is not a table")));
    };
    if let Some((other, _)) = entries.iter().find(|(k, _)| *k != key) {
        return Err(invalid(
            path,
            format!(
                "`[{table}]` has the key `{other}`, but it can have only `{key}`. A key for the whole file must be before the first table"
            ),
        ));
    }
    entries
        .get(key)
        .map(|item| strings_of(path, &format!("{table}.{key}"), item))
        .transpose()
}

/// The strings of the array `item`, which is the value of `key`.
fn strings_of(path: &Path, key: &str, item: &Item) -> Result<Vec<String>, Error> {
    let wrong = || invalid(path, format!("`{key}` is not an array of strings"));
    let array = item.as_array().ok_or_else(wrong)?;
    array
        .iter()
        .map(|v| v.as_str().map(str::to_owned).ok_or_else(wrong))
        .collect()
}

pub(crate) fn invalid(path: &Path, message: impl Into<String>) -> Error {
    Error::Setting {
        path: PathBuf::from(path),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(root: &Path) -> Dirs {
        Dirs {
            cache: root.join("cache"),
            config: root.join("config"),
            elan_home: Some(root.join("elan")),
        }
    }

    #[test]
    fn an_array_of_strings() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("zan.toml");
        assert_eq!(string_array(&path, "allow-build").unwrap(), None);
        fs::write(&path, "jobs = 2\n").unwrap();
        assert_eq!(string_array(&path, "allow-build").unwrap(), None);
        fs::write(&path, "allow-build = [\"mathlib\", \"aesop\"]\n").unwrap();
        assert_eq!(
            string_array(&path, "allow-build").unwrap(),
            Some(vec!["mathlib".to_owned(), "aesop".to_owned()])
        );
        for bad in [
            "allow-build = \"mathlib\"\n",
            "allow-build = [1]\n",
            "allow-build = [\n",
        ] {
            fs::write(&path, bad).unwrap();
            let e = string_array(&path, "allow-build").unwrap_err();
            assert!(matches!(e, Error::Setting { .. }), "{bad}: {e}");
        }
    }

    #[test]
    fn an_array_of_strings_in_a_table() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("zan.toml");
        let get = || table_array(&path, "test", "drivers");
        assert_eq!(get().unwrap(), None);
        for none in [
            "allow-build = []\n",
            "[test]\n",
            "[toolchain]\ndefault = \"x\"\n",
        ] {
            fs::write(&path, none).unwrap();
            assert_eq!(get().unwrap(), None, "{none}");
        }
        let two = Some(vec!["Tests".to_owned(), "dep/smoke".to_owned()]);
        for good in [
            "allow-build = []\n\n[test]\ndrivers = [\"Tests\", \"dep/smoke\"]\n",
            "test.drivers = [\"Tests\", \"dep/smoke\"]\n",
        ] {
            fs::write(&path, good).unwrap();
            assert_eq!(get().unwrap(), two, "{good}");
        }
        for (bad, message) in [
            ("test = 1\n", "`test` is not a table"),
            (
                "[test]\ndrivers = \"Tests\"\n",
                "`test.drivers` is not an array of strings",
            ),
            (
                "[test]\ndrivers = [1]\n",
                "`test.drivers` is not an array of strings",
            ),
            (
                "[test]\ndriver = [\"Tests\"]\n",
                "`[test]` has the key `driver`, but it can have only `drivers`",
            ),
            (
                "[test]\ndrivers = []\nallow-build = [\"mathlib\"]\n",
                "`[test]` has the key `allow-build`",
            ),
        ] {
            fs::write(&path, bad).unwrap();
            let e = get().unwrap_err();
            assert!(
                matches!(&e, Error::Setting { message: m, .. } if m.starts_with(message)),
                "{bad}: {e}"
            );
        }
    }

    #[test]
    fn unknown_keys_of_each_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("zan.toml");
        assert_eq!(unknown_keys(&path, ZanToml::Project), Vec::<String>::new());
        for (text, project, user) in [
            ("allow-build = []\n", &[][..], &[][..]),
            ("allow-builds = []\n", &["allow-builds"], &["allow-builds"]),
            ("[test]\ndrivers = []\n", &[], &["test.drivers"]),
            ("test.driver = []\n", &["test.driver"], &["test.driver"]),
            (
                "jobs = 2\n[toolchain]\ndefault = \"x\"\n",
                &["jobs", "toolchain.default"],
                &["jobs"],
            ),
            ("[network]\noffline = true\n", &["network"], &["network"]),
            ("allow-build = [\n", &[], &[]),
        ] {
            fs::write(&path, text).unwrap();
            assert_eq!(unknown_keys(&path, ZanToml::Project), project, "{text}");
            assert_eq!(unknown_keys(&path, ZanToml::User), user, "{text}");
        }
    }

    #[test]
    fn each_key_has_an_example_that_zan_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("zan.toml");
        for key in KEYS {
            fs::write(&path, key.example).unwrap();
            let doc = read(&path).unwrap().unwrap();
            let item = key
                .name
                .split('.')
                .try_fold(doc.as_item(), |item, name| item.get(name));
            assert!(item.is_some(), "{}", key.name);
            for file in key.files {
                assert_eq!(unknown_keys(&path, *file), Vec::<String>::new());
            }
        }
    }

    #[test]
    fn missing_files_have_no_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = Settings::load(&dirs(tmp.path())).unwrap();
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.default_toolchain(), None);
    }

    #[test]
    fn zan_comes_before_elan() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        fs::create_dir_all(dirs.elan_home.as_ref().unwrap()).unwrap();
        fs::write(
            dirs.elan_settings().unwrap(),
            "default_toolchain = \"stable\"\ntelemetry = false\nversion = \"12\"\n\n\
             [overrides]\n\"/a\" = \"leanprover/lean4:v4.1.0\"\n\"/b\" = \"leanprover/lean4:v4.2.0\"\n\"/c\" = 3\n",
        )
        .unwrap();
        let settings = Settings::load(&dirs).unwrap();
        assert_eq!(settings.default_toolchain(), Some(("stable", Owner::Elan)));
        assert_eq!(settings.elan_overrides.len(), 2);

        set_default(&dirs, Some("v4.3.0")).unwrap();
        assert_eq!(set_override(&dirs, "/a", Some("v4.4.0")).unwrap(), None);
        let settings = Settings::load(&dirs).unwrap();
        assert_eq!(settings.default_toolchain(), Some(("v4.3.0", Owner::Zan)));
        assert_eq!(
            settings.directory_override("/a"),
            Some(("v4.4.0", Owner::Zan))
        );
        assert_eq!(
            settings.directory_override("/b"),
            Some(("leanprover/lean4:v4.2.0", Owner::Elan))
        );
        assert_eq!(settings.directory_override("/c"), None);

        assert_eq!(
            set_override(&dirs, "/a", None).unwrap().as_deref(),
            Some("v4.4.0")
        );
        set_default(&dirs, None).unwrap();
        let settings = Settings::load(&dirs).unwrap();
        assert_eq!(settings.default_toolchain(), Some(("stable", Owner::Elan)));
        assert_eq!(
            settings.directory_override("/a"),
            Some(("leanprover/lean4:v4.1.0", Owner::Elan))
        );
    }

    #[test]
    fn writes_keep_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        fs::create_dir_all(&dirs.config).unwrap();
        let path = dirs.config.join(ZAN_TOML);
        fs::write(
            &path,
            "# My settings.\njobs = 6 # six\n\n[toolchain]\ndefault = \"v4.0.0\"\n",
        )
        .unwrap();
        set_default(&dirs, Some("leanprover/lean4:stable")).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# My settings.\njobs = 6 # six\n\n[toolchain]\ndefault = \"leanprover/lean4:stable\"\n"
        );

        set_override(&dirs, "/home/u/old", Some("leanprover/lean4:v4.36.0")).unwrap();
        let text = fs::read_to_string(dirs.config.join(OVERRIDES_TOML)).unwrap();
        assert!(text.starts_with(OVERRIDES_HEADER), "{text}");
        assert!(
            text.ends_with("[overrides]\n\"/home/u/old\" = \"leanprover/lean4:v4.36.0\"\n"),
            "{text}"
        );
        // Removing a key from a missing file writes nothing.
        fs::remove_file(dirs.config.join(OVERRIDES_TOML)).unwrap();
        assert_eq!(set_override(&dirs, "/x", None).unwrap(), None);
        assert!(!dirs.config.join(OVERRIDES_TOML).exists());
    }

    #[test]
    fn errors_name_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        fs::create_dir_all(&dirs.config).unwrap();
        let path = dirs.config.join(ZAN_TOML);
        for (text, message) in [
            (
                "[toolchain]\ndefault = 4\n",
                "`toolchain.default` is not a string",
            ),
            ("toolchain = 4\n", "`toolchain` is not a table"),
        ] {
            fs::write(&path, text).unwrap();
            let err = Settings::load(&dirs).unwrap_err();
            assert!(
                matches!(&err, Error::Setting { path: p, message: m } if *p == path && m == message),
                "{err:?}"
            );
            assert_eq!(err.code(), zan_errors::Code::SettingInvalid);
        }
        fs::write(&path, "toolchain = 4\n").unwrap();
        assert!(matches!(
            set_default(&dirs, Some("v4.0.0")),
            Err(Error::Setting { .. })
        ));
        fs::write(&path, "[toolchain\n").unwrap();
        assert!(matches!(Settings::load(&dirs), Err(Error::Setting { .. })));
    }

    #[test]
    fn a_bad_elan_file_stops_every_command() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        fs::create_dir_all(dirs.elan_home.as_ref().unwrap()).unwrap();
        let path = dirs.elan_settings().unwrap();
        for text in [
            "default_toolchain = \"stable\"\n",
            "version = \"3\"\n",
            "version = \"12\"\n[overrides]\n\"/a\" = \"bad name\"\n",
        ] {
            fs::write(&path, text).unwrap();
            let err = Settings::load(&dirs).unwrap_err();
            assert_eq!(err.code(), zan_errors::Code::SettingInvalid, "{text}");
        }
    }
}
