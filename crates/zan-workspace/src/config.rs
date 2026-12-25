//! What the workspace takes from a lakefile, and the readers of lakefiles.

use std::path::{Path, PathBuf};
use std::{fmt, fs, io};

use zan_errors::{Code, Diagnostic};
use zan_imports::{Name, Part};
use zan_lakefile::{FieldValue, LakeVersion, Lakefile, LakefileError, LeanName, NamePart};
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
    /// The `packagesDir`. `None` means the default of Lake,
    /// `.lake/packages`.
    pub packages_dir: Option<String>,
    /// The `manifestFile`, if the lakefile gives one. Lake uses
    /// `lake-manifest.json` when it does not.
    pub manifest_file: Option<String>,
    /// The `fixedToolchain` option.
    pub fixed_toolchain: bool,
    /// The number of `post_update` hooks. Only a `lakefile.lean` can
    /// have them. `lake update` runs them after it writes the manifest.
    /// `None` means that the reader could not count them: Lake's
    /// `translate-config` gives no hooks, so its answer has `null` here.
    pub post_update_hooks: Option<u64>,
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
            post_update_hooks: Some(0),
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
    /// Lake cannot load the `lakefile.toml`. The error has the path of the
    /// file.
    Lakefile(LakefileError),
    /// The lakefile cannot be read from the disk.
    Io(io::Error),
    /// The toolchain is a release of Lean before [`LakeVersion::OLDEST`].
    OldLean {
        /// The toolchain, as in `lean-toolchain`.
        toolchain: String,
    },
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
            ReadError::Lakefile(e) => e.code(),
            ReadError::Io(e) => Code::of_io(e),
            ReadError::Unsupported { .. } => Code::Internal,
            ReadError::Invalid { .. } => Code::LakefileInvalid,
            ReadError::OldLean { .. } => Code::LeanTooOld,
        }
    }

    /// Make a diagnostic for the error.
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            ReadError::Probe(e) => e.to_diagnostic(),
            ReadError::Lakefile(e) => e.to_diagnostic(),
            ReadError::Io(e) => Diagnostic::new(self.code(), self.to_string()).cause(e.to_string()),
            ReadError::OldLean { .. } => {
                Diagnostic::new(self.code(), self.to_string()).hint(format!(
                    "Use Lean {}.0 or later, or run Lake itself, such as `lake build`, `lake update` or `lake exe cache get`",
                    LakeVersion::OLDEST
                ))
            }
            _ => Diagnostic::new(self.code(), self.to_string()),
        }
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Probe(e) => e.fmt(f),
            ReadError::Lakefile(e) => e.fmt(f),
            ReadError::Io(_) => f.write_str("could not read the lakefile"),
            ReadError::OldLean { toolchain } => write!(
                f,
                "zan needs Lean {}.0 or later for this, and the toolchain is {toolchain}",
                LakeVersion::OLDEST
            ),
            ReadError::Unsupported { lang } => {
                write!(f, "this reader cannot read a {}", file_name(*lang))
            }
            ReadError::Invalid { message } => f.write_str(message),
        }
    }
}

impl From<ReadError> for Diagnostic {
    fn from(e: ReadError) -> Diagnostic {
        e.to_diagnostic()
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ReadError::Probe(e) => Some(e),
            ReadError::Lakefile(e) => Some(e),
            ReadError::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// The release of Lake in `toolchain`, a name as in `lean-toolchain`. With
/// no toolchain, or with one that zan does not know, such as a nightly, it
/// is [`LakeVersion::NEWEST`].
///
/// # Errors
///
/// [`ReadError::OldLean`] for a release of Lean that is too old for zan.
/// Each command that reads or writes a project itself gives this error.
pub fn lake_version(toolchain: Option<&str>) -> Result<LakeVersion, ReadError> {
    let Some(toolchain) = toolchain else {
        return Ok(LakeVersion::NEWEST);
    };
    LakeVersion::of_toolchain(toolchain).ok_or_else(|| ReadError::OldLean {
        toolchain: toolchain.trim().to_owned(),
    })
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
        let loaded = self
            .probe
            .load(self.toolchain, &request_of(at))
            .map_err(ReadError::Probe)?;
        if !loaded.messages.is_empty() {
            self.messages.push((at.path(), loaded.messages));
        }
        config_of(&loaded.output)
    }
}

/// The request to the probe for the lakefile at `at`. The probe reads the
/// name with Lean's `String.toName`, so the name has its escapes:
/// `«Http.lean»` is one part, and `Http.lean` would be two.
fn request_of(at: &ConfigAt<'_>) -> Request {
    let mut request = Request::new(at.ws_dir, at.file);
    request.rel_dir = PathBuf::from(at.rel_dir);
    request.idx = at.idx;
    request.name = at.name.map_or_else(String::new, Name::to_string);
    request
}

/// The reader of both lakefile languages, as `zan` uses it.
///
/// It reads a `lakefile.toml` with `zan-lakefile`, with the rules of the
/// Lake of the workspace toolchain, and a `lakefile.lean` with
/// `zan-probe`. Lake reads the lakefiles of all packages with the Lake of
/// the root, so one reader serves the whole workspace. With no probe, a
/// `lakefile.lean` gives [`ReadError::Unsupported`].
///
/// ```
/// use std::fs;
/// use zan_workspace::{ConfigReader, Lakefiles, Workspace, find_root};
///
/// let dir = tempfile::tempdir()?;
/// fs::write(dir.path().join("lakefile.toml"), "name = \"demo\"\nnmae = 1\n")?;
/// let found = find_root(dir.path(), None)?;
/// let mut reader = Lakefiles::new(Some("leanprover/lean4:v4.36.0\n"));
/// let ws = Workspace::load(&found, &mut reader)?;
/// assert_eq!(ws.config.name.to_string(), "demo");
/// assert_eq!(reader.warnings().len(), 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct Lakefiles<'a> {
    toolchain: Option<String>,
    probe: Option<ProbeReader<'a>>,
    warnings: Vec<Diagnostic>,
}

impl<'a> Lakefiles<'a> {
    /// A reader for a workspace with this `lean-toolchain` text. The
    /// white space at the start and at the end does not count, as in
    /// [`Workspace::load`](crate::Workspace::load). With no toolchain,
    /// or with one that zan does not know, such as a nightly, it uses the
    /// newest rules of Lake that zan knows.
    pub fn new(toolchain: Option<&str>) -> Self {
        let toolchain = toolchain.map(str::trim_ascii);
        Lakefiles {
            toolchain: toolchain.map(str::to_owned),
            probe: None,
            warnings: Vec::new(),
        }
    }

    /// Read each `lakefile.lean` with `probe` and `toolchain`.
    #[must_use]
    pub fn with_probe(mut self, probe: &'a Probe, toolchain: &'a Toolchain) -> Self {
        self.probe = Some(ProbeReader::new(probe, toolchain));
        self
    }

    /// The warnings about the lakefiles that the reader read: a key in a
    /// `lakefile.toml` that Lake does not read (Z0314).
    pub fn warnings(&self) -> &[Diagnostic] {
        &self.warnings
    }

    /// The messages of Lean about each `lakefile.lean`, as
    /// [`ProbeReader::messages`] gives them.
    pub fn messages(&self) -> &[(PathBuf, String)] {
        self.probe.as_ref().map_or(&[], ProbeReader::messages)
    }
}

impl ConfigReader for Lakefiles<'_> {
    fn read(&mut self, at: &ConfigAt<'_>) -> Result<PackageConfig, ReadError> {
        match at.lang {
            ConfigLang::Lean => match &mut self.probe {
                Some(probe) => probe.read(at),
                None => Err(ReadError::Unsupported { lang: at.lang }),
            },
            ConfigLang::Toml => {
                let lake = lake_version(self.toolchain.as_deref())?;
                let path = at.path();
                let text = fs::read_to_string(&path).map_err(ReadError::Io)?;
                let file = path.display().to_string();
                let lakefile = Lakefile::parse(&file, &text, lake).map_err(ReadError::Lakefile)?;
                self.warnings.extend(
                    lakefile
                        .unknown_keys()
                        .iter()
                        .map(|key| key.to_diagnostic(&file)),
                );
                config_of_toml(&lakefile)
            }
        }
    }
}

/// The configuration of a `lakefile.toml`.
///
/// Lake before v4.32.0 keeps the `version` of a `require` as text. For a
/// `require` with a source it has no effect. For one from Reservoir,
/// `git#REV` is a revision, and other text is
/// [`InputVer::Unsupported`]: the resolver fails when it must fetch the
/// package, as Lake does.
///
/// # Errors
///
/// A version range of Lake v4.32.0 or later that `zan-version` does not
/// read. `zan-lakefile` checks the range first, so this does not
/// happen.
pub fn config_of_toml(lakefile: &Lakefile) -> Result<PackageConfig, ReadError> {
    let config = lakefile.config();
    let text = |key: &str| match config.package.get(key) {
        Some(FieldValue::String(s) | FieldValue::OptString(Some(s))) => Some(s.clone()),
        _ => None,
    };
    let requires = config
        .requires
        .iter()
        .map(toml_require)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PackageConfig {
        name: name_of(&config.name),
        requires,
        packages_dir: text("packagesDir"),
        manifest_file: text("manifestFile"),
        fixed_toolchain: matches!(
            config.package.get("fixedToolchain"),
            Some(FieldValue::Bool(true) | FieldValue::OptBool(Some(true)))
        ),
        post_update_hooks: Some(0),
    })
}

/// A `[[require]]` of a `lakefile.toml` as the resolver takes it.
fn toml_require(r: &zan_lakefile::Require) -> Result<Require, ReadError> {
    let name = name_of(&r.name);
    let invalid = |e: &dyn fmt::Display| ReadError::Invalid {
        message: format!(
            "the `require` of `{}`: invalid dependency version constraint: {e}",
            name.to_string_unescaped()
        ),
    };
    let version = match &r.version {
        zan_lakefile::RequireVersion::None
        | zan_lakefile::RequireVersion::Input(zan_lakefile::InputVer::None) => InputVer::None,
        // Lake before v4.32.0 uses the text only for a package from
        // Reservoir, and supports only `git#REV` there.
        zan_lakefile::RequireVersion::Text(_) if r.source.is_some() => InputVer::None,
        zan_lakefile::RequireVersion::Text(text) => match text.strip_prefix("git#") {
            Some(rev) => InputVer::Git(rev.to_owned()),
            None => InputVer::Unsupported(text.clone()),
        },
        zan_lakefile::RequireVersion::Input(zan_lakefile::InputVer::Git(rev)) => {
            InputVer::Git(rev.clone())
        }
        zan_lakefile::RequireVersion::Input(zan_lakefile::InputVer::Range(range)) => {
            InputVer::Ver(VerRange::parse(&range.to_string()).map_err(|e| invalid(&e))?)
        }
    };
    let source = r.source.as_ref().map(|source| match source {
        zan_lakefile::Source::Path { dir, copy } => RequireSource::Path {
            dir: dir.clone(),
            copy: *copy,
        },
        zan_lakefile::Source::Git { url, rev, sub_dir } => RequireSource::Git {
            url: url.clone(),
            rev: rev.clone(),
            sub_dir: sub_dir.clone(),
        },
    });
    Ok(Require {
        name,
        scope: r.scope.clone(),
        version,
        source,
    })
}

/// The same name with the types of `zan-imports`.
fn name_of(name: &LeanName) -> Name {
    Name::from_parts(
        name.parts()
            .iter()
            .map(|part| match part {
                NamePart::Str(s) => Part::Str(s.clone()),
                NamePart::Num(digits) => Part::Num(digits.clone()),
            })
            .collect(),
    )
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
        // `null` (or anything that is not a count) means that the hooks
        // are not known. An answer with no field has no hooks.
        post_update_hooks: output
            .json()
            .get("post_update_hooks")
            .map_or(Some(0), serde_json::Value::as_u64),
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
/// `«doc-gen4»` or `«Http.lean»`. The probe writes the escapes, as Lake
/// does in `lake-manifest.json`. Text that is not a name, such as
/// `doc-gen4` with no escapes, becomes one part. The user can type such
/// text on the command line.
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

    fn at(name: &Name) -> ConfigAt<'_> {
        ConfigAt {
            ws_dir: Path::new("/ws"),
            rel_dir: ".lake/packages/http",
            file: "lakefile.lean",
            lang: ConfigLang::Lean,
            name: Some(name),
            idx: 1,
        }
    }

    #[test]
    fn the_probe_gets_the_name_with_escapes() {
        let http = Name::from_strs(["Http.lean"]);
        assert_eq!(request_of(&at(&http)).name, "«Http.lean»");
        let doc_gen = Name::from_strs(["doc-gen4"]);
        assert_eq!(request_of(&at(&doc_gen)).name, "«doc-gen4»");
        let two = Name::from_strs(["Http", "lean"]);
        assert_eq!(request_of(&at(&two)).name, "Http.lean");
        let root = ConfigAt {
            name: None,
            idx: 0,
            rel_dir: ".",
            ..at(&two)
        };
        assert_eq!(request_of(&root).name, "");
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

    #[test]
    fn the_count_of_post_update_hooks() {
        assert_eq!(
            config_of(&output(r#"{"name": "demo"}"#, ""))
                .unwrap()
                .post_update_hooks,
            Some(0)
        );
        let json = r#"{"schema": "zan-probe/1", "probe": {"epoch": 1, "lean_githash": "abc"},
            "package": {"name": "mathlib"}, "requires": [], "lean_libs": [],
            "lean_exes": [], "input_files": [], "input_dirs": [], "post_update_hooks": 1}"#;
        let out = ProbeOutput::parse(json.as_bytes(), 1, "abc").unwrap();
        assert_eq!(config_of(&out).unwrap().post_update_hooks, Some(1));
        // Lake's `translate-config` cannot count the hooks.
        let unknown = json.replace(r#""post_update_hooks": 1"#, r#""post_update_hooks": null"#);
        let out = ProbeOutput::parse(unknown.as_bytes(), 1, "abc").unwrap();
        assert_eq!(config_of(&out).unwrap().post_update_hooks, None);
    }
}
