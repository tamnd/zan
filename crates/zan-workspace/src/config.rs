//! What the workspace takes from a lakefile, and the readers of lakefiles.

use std::fmt;
use std::path::{Path, PathBuf};

use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_probe::{Probe, ProbeOutput, Request, Toolchain};
use zan_resolver::{ConfigLang, InputVer, Require, RequireSource};
use zan_version::lake::VerRange;

/// The parts of a lakefile that decide the package graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageConfig {
    /// The `name` of the package.
    pub name: Name,
    /// The `require`s, in the order of the lakefile.
    pub requires: Vec<Require>,
    /// The `packagesDir`, if the lakefile gives one. Lake uses
    /// `.lake/packages` when it does not.
    pub packages_dir: Option<String>,
    /// The `manifestFile`, if the lakefile gives one. Lake uses
    /// `lake-manifest.json` when it does not.
    pub manifest_file: Option<String>,
    /// The `fixedToolchain` option.
    pub fixed_toolchain: bool,
}

impl PackageConfig {
    /// A configuration with this name and no other fields.
    pub fn new(name: Name) -> PackageConfig {
        PackageConfig {
            name,
            requires: Vec::new(),
            packages_dir: None,
            manifest_file: None,
            fixed_toolchain: false,
        }
    }
}

/// A lakefile to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigAt<'a> {
    /// The workspace root.
    pub ws_dir: &'a Path,
    /// The package directory, relative to the workspace root, with `/`
    /// between parts. `.` is the root package. A path dependency can have
    /// an absolute directory.
    pub rel_dir: &'a str,
    /// The lakefile, relative to the package directory, for example
    /// `lakefile.lean`.
    pub file: &'a str,
    /// The language of the lakefile.
    pub lang: ConfigLang,
    /// The name of the package in the manifest. The root package has none.
    pub name: Option<&'a Name>,
    /// The place of the package in the workspace. The root package is 0,
    /// and the packages of the manifest follow in the order of the
    /// manifest.
    pub idx: u32,
}

impl ConfigAt<'_> {
    /// The package directory.
    pub fn package_dir(&self) -> PathBuf {
        if self.rel_dir == "." {
            self.ws_dir.to_path_buf()
        } else {
            self.ws_dir.join(self.rel_dir)
        }
    }

    /// The lakefile.
    pub fn path(&self) -> PathBuf {
        self.package_dir().join(self.file)
    }
}

/// Something that reads lakefiles.
///
/// The workspace reads each lakefile through this trait, so the reader of
/// each language can change without a change to the rest of the crate,
/// and tests can give the answers from a table.
pub trait ConfigReader {
    /// Read the lakefile at `at`.
    ///
    /// # Errors
    ///
    /// The lakefile cannot be read or is not valid.
    fn read(&mut self, at: &ConfigAt<'_>) -> Result<PackageConfig, ReadError>;
}

/// A failure to read a lakefile.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReadError {
    /// The probe could not read the `lakefile.lean`.
    Probe(zan_probe::Error),
    /// The reader cannot read lakefiles of this language.
    Unsupported {
        /// The language.
        lang: ConfigLang,
    },
    /// The lakefile gives a value that Lake does not accept.
    Invalid {
        /// What is wrong, as one sentence.
        message: String,
    },
}

impl ReadError {
    /// The zan code of the error.
    pub fn code(&self) -> Code {
        match self {
            ReadError::Probe(e) => e.code(),
            ReadError::Unsupported { .. } => Code::Internal,
            ReadError::Invalid { .. } => Code::LakefileInvalid,
        }
    }

    /// Make a diagnostic for the error.
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            ReadError::Probe(e) => e.to_diagnostic(),
            _ => Diagnostic::new(self.code(), self.to_string()),
        }
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Probe(e) => e.fmt(f),
            ReadError::Unsupported { lang } => {
                write!(f, "this reader cannot read a {}", file_name(*lang))
            }
            ReadError::Invalid { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ReadError::Probe(e) => Some(e),
            _ => None,
        }
    }
}

/// The usual name of a lakefile in this language.
pub(crate) fn file_name(lang: ConfigLang) -> &'static str {
    match lang {
        ConfigLang::Lean => "lakefile.lean",
        ConfigLang::Toml => "lakefile.toml",
    }
}

/// A reader of `lakefile.lean` through `zan-probe`, with one toolchain.
///
/// It reads no `lakefile.toml`: for one, it gives
/// [`ReadError::Unsupported`].
#[derive(Debug)]
pub struct ProbeReader<'a> {
    probe: &'a Probe,
    toolchain: &'a Toolchain,
    messages: Vec<(PathBuf, String)>,
}

impl<'a> ProbeReader<'a> {
    /// A reader that runs `probe` with `toolchain`.
    pub fn new(probe: &'a Probe, toolchain: &'a Toolchain) -> Self {
        ProbeReader {
            probe,
            toolchain,
            messages: Vec::new(),
        }
    }

    /// The messages of Lean about each lakefile that the probe read, for
    /// example warnings. A lakefile from the cache gives none.
    pub fn messages(&self) -> &[(PathBuf, String)] {
        &self.messages
    }
}

impl ConfigReader for ProbeReader<'_> {
    fn read(&mut self, at: &ConfigAt<'_>) -> Result<PackageConfig, ReadError> {
        if at.lang != ConfigLang::Lean {
            return Err(ReadError::Unsupported { lang: at.lang });
        }
        let mut request = Request::new(at.ws_dir, at.file);
        request.rel_dir = PathBuf::from(at.rel_dir);
        request.idx = at.idx;
        request.name = at.name.map_or_else(String::new, Name::to_string_unescaped);
        let loaded = self
            .probe
            .load(self.toolchain, &request)
            .map_err(ReadError::Probe)?;
        if !loaded.messages.is_empty() {
            self.messages.push((at.path(), loaded.messages));
        }
        config_of(&loaded.output)
    }
}

/// The configuration in the output of the probe.
///
/// # Errors
///
/// The output has no package name, or a `require` has a version range
/// that Lake does not accept.
pub fn config_of(output: &ProbeOutput) -> Result<PackageConfig, ReadError> {
    let name = output.name().ok_or_else(|| ReadError::Invalid {
        message: "the lakefile gives no package name".to_owned(),
    })?;
    let package = output.package();
    let text = |key: &str| package.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    let requires = output
        .requires()
        .into_iter()
        .map(require_of)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PackageConfig {
        name: lake_name(name),
        requires,
        packages_dir: text("packagesDir"),
        manifest_file: text("manifestFile"),
        fixed_toolchain: package
            .get("fixedToolchain")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    })
}

/// A `require` of the probe as the resolver takes it.
fn require_of(r: zan_probe::Require) -> Result<Require, ReadError> {
    let version = match r.version {
        None => InputVer::None,
        Some(zan_probe::Version::Git(rev)) => InputVer::Git(rev),
        Some(zan_probe::Version::Range(range)) => {
            InputVer::Ver(VerRange::parse(&range).map_err(|e| ReadError::Invalid {
                message: format!(
                    "the `require` of `{}`: invalid dependency version constraint: {e}",
                    r.name
                ),
            })?)
        }
    };
    let source = r.source.map(|source| match source {
        zan_probe::Source::Path { dir, copy } => RequireSource::Path { dir, copy },
        zan_probe::Source::Git { url, rev, sub_dir } => RequireSource::Git { url, rev, sub_dir },
    });
    Ok(Require {
        name: lake_name(&r.name),
        scope: r.scope,
        version,
        source,
    })
}

/// A Lean name from the text that the probe gives.
///
/// The text is the name with escapes, as Lean writes it, for example
/// `«doc-gen4»` or `«Http.lean»`. A probe of today writes names without
/// escapes. For such text, a name that is not a plain identifier, such
/// as `doc-gen4`, becomes one part. But the text `Http.lean` then gives
/// the parts `Http` and `lean`, also for `package «Http.lean»`. 15 of
/// the 1018 packages of Reservoir have a dot in the name. The probe will
/// write the escapes, and this gap then goes away.
pub fn lake_name(text: &str) -> Name {
    let parsed = Name::parse(text);
    if parsed.is_anonymous() {
        Name::from_strs([text])
    } else {
        parsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(package: &str, requires: &str) -> ProbeOutput {
        let json = format!(
            r#"{{"schema": "zan-probe/1", "probe": {{"epoch": 1, "lean_githash": "abc"}},
                "package": {package}, "requires": [{requires}], "lean_libs": [],
                "lean_exes": [], "input_files": [], "input_dirs": []}}"#
        );
        ProbeOutput::parse(json.as_bytes(), 1, "abc").unwrap()
    }

    fn require(name: &str, version: &str, src: &str) -> String {
        format!(
            r#"{{"name": "{name}", "scope": "", "version": {version}, "src": {src},
                "options": {{}}, "static": true, "pos": null}}"#
        )
    }

    #[test]
    fn names() {
        assert_eq!(lake_name("batteries"), Name::from_strs(["batteries"]));
        assert_eq!(lake_name("doc-gen4"), Name::from_strs(["doc-gen4"]));
        assert_eq!(lake_name("«doc-gen4»"), Name::from_strs(["doc-gen4"]));
        assert_eq!(lake_name("Http.lean"), Name::from_strs(["Http", "lean"]));
        assert_eq!(lake_name("«Http.lean»"), Name::from_strs(["Http.lean"]));
    }

    #[test]
    fn the_config_in_the_probe_output() {
        let requires = [
            require(
                "batteries",
                r#"{"kind": "git", "rev": "main"}"#,
                r#"{"type": "git", "url": "https://example.com/b", "rev": null, "subDir": "lib"}"#,
            ),
            require(
                "«doc-gen4»",
                r#"{"kind": "ver", "range": "^1.0"}"#,
                r#"{"type": "path", "dir": "../d", "copy": true}"#,
            ),
            require("plain", "null", "null"),
        ];
        let out = output(
            r#"{"name": "demo", "packagesDir": "deps", "fixedToolchain": true}"#,
            &requires.join(", "),
        );
        let config = config_of(&out).unwrap();
        assert_eq!(config.name, Name::from_strs(["demo"]));
        assert_eq!(config.packages_dir.as_deref(), Some("deps"));
        assert_eq!(config.manifest_file, None);
        assert!(config.fixed_toolchain);
        assert_eq!(config.requires.len(), 3);
        assert_eq!(config.requires[0].version, InputVer::Git("main".to_owned()));
        assert_eq!(
            config.requires[0].source,
            Some(RequireSource::Git {
                url: "https://example.com/b".to_owned(),
                rev: None,
                sub_dir: Some("lib".to_owned()),
            })
        );
        assert_eq!(config.requires[1].name, Name::from_strs(["doc-gen4"]));
        assert!(matches!(config.requires[1].version, InputVer::Ver(_)));
        assert_eq!(
            config.requires[1].source,
            Some(RequireSource::Path {
                dir: "../d".to_owned(),
                copy: true,
            })
        );
        assert_eq!(config.requires[2].version, InputVer::None);
        assert_eq!(config.requires[2].source, None);

        let bad = output(
            r#"{"name": "demo"}"#,
            &require("x", r#"{"kind": "ver", "range": "1.0.0"}"#, "null"),
        );
        let err = config_of(&bad).unwrap_err();
        assert_eq!(err.code(), Code::LakefileInvalid);
        assert!(
            err.to_string()
                .starts_with("the `require` of `x`: invalid dependency version constraint: "),
            "{err}"
        );
        assert!(config_of(&output("{}", "")).is_err());
    }
}
