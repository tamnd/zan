//! elan's `settings.toml`, read and written as elan 4.5.0 does.
//!
//! Only the elan proxy writes this file, for `elan default` and
//! `elan override`. The commands of zan never write it.
//!
//! elan reads the file into a struct and writes the struct back with the
//! `toml` crate 0.5. Thus a write drops comments and unknown keys, puts the
//! keys in alphabetical order, and puts the values before the
//! `[overrides]` table. [`ElanSettings::to_text`] makes the same bytes. elan
//! truncates the file and writes it again, with no lock. zan writes a
//! temporary file and renames it, so that a reader never sees a part of the
//! file. There is no lock, as in elan.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

use toml_edit::DocumentMut;

use crate::Error;
use crate::settings::invalid;

/// The values of `version` that elan 4.5.0 reads.
pub const SUPPORTED_VERSIONS: [&str; 2] = ["2", "12"];

/// The `version` of a new file.
pub const DEFAULT_VERSION: &str = "12";

/// The content of elan's `settings.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElanSettings {
    /// The format version, `"2"` or `"12"`.
    pub version: String,
    /// The default toolchain, as the user wrote it.
    pub default_toolchain: Option<String>,
    /// The overrides: a directory and a toolchain name.
    pub overrides: BTreeMap<String, String>,
    /// The telemetry setting. elan keeps it and does not use it.
    pub telemetry: bool,
    /// Where elan finds a GitHub token: `gh` or `none`.
    pub github_token_source: Option<String>,
}

impl Default for ElanSettings {
    fn default() -> Self {
        Self {
            version: DEFAULT_VERSION.to_owned(),
            default_toolchain: None,
            overrides: BTreeMap::new(),
            telemetry: false,
            github_token_source: None,
        }
    }
}

impl ElanSettings {
    /// Parse the text of the file at `path`, as elan's `Settings::parse`.
    ///
    /// An override that is not a string is dropped. An override that is
    /// not a valid toolchain name is an error, as in elan.
    pub fn parse(path: &Path, text: &str) -> Result<Self, Error> {
        let doc = text
            .parse::<DocumentMut>()
            .map_err(|e| invalid(path, e.message()))?;
        let version = string(path, &doc, "version")?
            .ok_or_else(|| invalid(path, "the `version` key is missing"))?;
        if !SUPPORTED_VERSIONS.contains(&version.as_str()) {
            return Err(invalid(
                path,
                format!("elan does not know the metadata version `{version}`"),
            ));
        }
        let default_toolchain = string(path, &doc, "default_toolchain")?;
        let telemetry = match doc.get("telemetry") {
            None => false,
            Some(item) => item
                .as_bool()
                .ok_or_else(|| invalid(path, "`telemetry` is not a boolean"))?,
        };
        let github_token_source = string(path, &doc, "github_token_source")?;
        let mut overrides = BTreeMap::new();
        if let Some(item) = doc.get("overrides") {
            let table = item
                .as_table_like()
                .ok_or_else(|| invalid(path, "`overrides` is not a table"))?;
            for (key, value) in table.iter() {
                let Some(name) = value.as_str() else {
                    continue;
                };
                if !is_resolved_name(name) {
                    return Err(invalid(
                        path,
                        format!("the override for `{key}` is not a valid toolchain name: `{name}`"),
                    ));
                }
                overrides.insert(key.to_owned(), name.to_owned());
            }
        }
        Ok(Self {
            version,
            default_toolchain,
            overrides,
            telemetry,
            github_token_source,
        })
    }

    /// The text that elan writes. The values come first, in alphabetical
    /// order, then the `[overrides]` table:
    ///
    /// ```text
    /// default_toolchain = "leanprover/lean4:v4.37.1"
    /// telemetry = false
    /// version = "12"
    ///
    /// [overrides]
    /// "/home/me/proj" = "leanprover/lean4:v4.38.0-rc1"
    /// ```
    pub fn to_text(&self) -> String {
        let mut text = String::new();
        if let Some(name) = &self.default_toolchain {
            let _ = writeln!(text, "default_toolchain = {}", quote(name));
        }
        if let Some(source) = &self.github_token_source {
            let _ = writeln!(text, "github_token_source = {}", quote(source));
        }
        let _ = writeln!(text, "telemetry = {}", self.telemetry);
        let _ = writeln!(text, "version = {}", quote(&self.version));
        text.push_str("\n[overrides]\n");
        for (key, name) in &self.overrides {
            let _ = writeln!(text, "{} = {}", key_text(key), quote(name));
        }
        text
    }

    /// Read the file. A missing file gives `None`.
    pub fn read(path: &Path) -> Result<Option<Self>, Error> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(path, &text).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                Err(invalid(path, "the file is not UTF-8"))
            }
            Err(e) => Err(Error::io("read", path)(e)),
        }
    }

    /// Read the file. As in elan, a missing file is written with the
    /// default settings first.
    pub fn read_or_create(path: &Path) -> Result<Self, Error> {
        if let Some(settings) = Self::read(path)? {
            return Ok(settings);
        }
        let settings = Self::default();
        settings.write(path)?;
        Ok(settings)
    }

    /// Write the file atomically. If the file is a symbolic link, zan
    /// writes the target, as elan does. The file keeps its permissions.
    pub fn write(&self, path: &Path) -> Result<(), Error> {
        let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
        }
        let options = zan_fs::AtomicOptions::new();
        #[cfg(unix)]
        let options = match fs::metadata(&path) {
            Ok(meta) => {
                use std::os::unix::fs::PermissionsExt as _;
                options.mode(meta.permissions().mode() & 0o7777)
            }
            Err(_) => options,
        };
        let mut file = options.create(&path)?;
        io::Write::write_all(&mut file, self.to_text().as_bytes())
            .map_err(Error::io("write", file.temp_path().to_path_buf()))?;
        file.commit()?;
        Ok(())
    }

    /// Add an override, as elan's `add_override`.
    pub fn add_override(&mut self, dir: &Path, name: &str) {
        self.overrides.insert(override_key(dir), name.to_owned());
    }

    /// Remove an override, as elan's `remove_override`. Gives `true` if
    /// the directory had an override.
    pub fn remove_override(&mut self, dir: &Path) -> bool {
        self.overrides.remove(&override_key(dir)).is_some()
    }
}

/// The key of an override for a directory, as elan's `path_to_key`: the
/// canonical path if the directory exists, else the path as it is.
pub fn override_key(dir: &Path) -> String {
    let path = if dir.exists() {
        // On Windows the key keeps the `\\?\` prefix, as in elan.
        fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
    } else {
        dir.to_path_buf()
    };
    path.display().to_string()
}

/// True if elan's `ToolchainDesc::from_resolved_str` reads the name: an
/// absolute Unix path, or a name in elan's grammar.
fn is_resolved_name(name: &str) -> bool {
    name.starts_with('/') || zan_version::match_grammar(name).is_some()
}

/// The string at a top-level key. A value of another type is an error.
fn string(path: &Path, doc: &DocumentMut, key: &str) -> Result<Option<String>, Error> {
    match doc.get(key) {
        None => Ok(None),
        Some(item) => item
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| invalid(path, format!("`{key}` is not a string"))),
    }
}

/// A key as the `toml` crate 0.5 writes it: bare if it has only ASCII
/// letters, digits, `-` and `_`, else a basic string.
fn key_text(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if bare { key.to_owned() } else { quote(key) }
}

/// A basic TOML string, with the escapes of the `toml` crate 0.5.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c <= '\u{1f}' || c == '\u{7f}' => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<ElanSettings, Error> {
        ElanSettings::parse(Path::new("settings.toml"), text)
    }

    #[test]
    fn default_text_is_the_text_of_elan() {
        assert_eq!(
            ElanSettings::default().to_text(),
            "telemetry = false\nversion = \"12\"\n\n[overrides]\n"
        );
    }

    #[test]
    fn a_write_drops_comments_and_unknown_keys() {
        let text = "# mine\nversion = \"2\"\nextra = 1\ntelemetry = true\n\
                    github_token_source = \"none\"\ndefault_toolchain = \"stable\"\n\
                    [overrides]\n\"/b\" = \"leanprover/lean4:v4.1.0\"\n\"/a\" = \"mylink\"\n\"/c\" = 3\n";
        let settings = parse(text).unwrap();
        assert_eq!(
            settings.to_text(),
            "default_toolchain = \"stable\"\ngithub_token_source = \"none\"\n\
             telemetry = true\nversion = \"2\"\n\n[overrides]\n\
             \"/a\" = \"mylink\"\n\"/b\" = \"leanprover/lean4:v4.1.0\"\n"
        );
    }

    #[test]
    fn keys_and_strings_are_quoted_as_toml_does() {
        assert_eq!(key_text("abc-1_X"), "abc-1_X");
        assert_eq!(key_text(""), "\"\"");
        assert_eq!(key_text("/a b"), "\"/a b\"");
        assert_eq!(quote("a\"b\\c\td\u{1}é"), "\"a\\\"b\\\\c\\td\\u0001é\"");
    }

    #[test]
    fn bad_files_are_errors() {
        assert!(parse("telemetry = false\n").is_err());
        assert!(parse("version = \"3\"\n").is_err());
        assert!(parse("version = 12\n").is_err());
        assert!(parse("version = \"12\"\ntelemetry = \"no\"\n").is_err());
        assert!(parse("version = \"12\"\noverrides = 1\n").is_err());
        assert!(parse("version = \"12\"\n[overrides]\n\"/a\" = \"no/such/name\"\n").is_err());
        assert!(parse("version = \"12\"\n[overrides]\n\"/a\" = \"/opt/lean\"\n").is_ok());
    }

    #[test]
    fn overrides_use_canonical_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        fs::create_dir(&dir).unwrap();
        let mut settings = ElanSettings::default();
        settings.add_override(&dir.join("."), "v4.1.0");
        let key = fs::canonicalize(&dir).unwrap().display().to_string();
        assert_eq!(
            settings.overrides.get(&key).map(String::as_str),
            Some("v4.1.0")
        );
        assert!(settings.remove_override(&dir));
        assert!(!settings.remove_override(&dir));
        settings.add_override(Path::new("/no/such/dir"), "v4.1.0");
        assert!(settings.overrides.contains_key("/no/such/dir"));
    }

    #[test]
    fn write_creates_the_file_and_keeps_its_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("elan").join("settings.toml");
        let settings = ElanSettings::read_or_create(&path).unwrap();
        assert_eq!(settings, ElanSettings::default());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            ElanSettings::default().to_text()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            settings.write(&path).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
