//! The configuration that Lake reads from `lakefile.toml`.
//!
//! The types follow `PackageConfig`, `LeanLibConfig`, `LeanExeConfig`,
//! `InputFileConfig`, `InputDirConfig`, `Dependency` and `CacheService`
//! of Lake. A field that the file does not set has the default of Lake.

use std::fmt;

use crate::lean_name::LeanName;
use crate::ver::{InputVer, StdVer};

/// What Lake reads from a `lakefile.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The `name` of the package, read with `stringToLegalOrSimpleName`.
    pub name: LeanName,
    /// The fields of `PackageConfig`, with `LeanConfig` and
    /// `WorkspaceConfig`, that the Lake version knows.
    pub package: Fields,
    /// The `[[require]]` entries, in the order of the file.
    pub requires: Vec<Require>,
    /// The targets, in the order of the file for each kind. The kinds
    /// come in the order of [`TargetKind`]. Before Lake v4.19.0, Lake keeps
    /// the first of two libraries, or two executables, with the same name.
    pub targets: Vec<Target>,
    /// `defaultTargets`.
    pub default_targets: Vec<LeanName>,
    /// The `[[cache_service]]` entries (Lake v4.37.0 and later), sorted by
    /// name. A later entry with the same name replaces an earlier one.
    pub cache_services: Vec<CacheService>,
}

/// The fields of a configuration, by the name that Lake gives them, in a
/// fixed order. There is a value for each field that the Lake version
/// knows: the value of the file, or else the default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fields {
    pub(crate) values: Vec<(&'static str, FieldValue)>,
}

impl Fields {
    /// The value of a field, or `None` if this Lake version does not have
    /// the field.
    ///
    /// ```
    /// use zan_lakefile::{FieldValue, LakeVersion, Lakefile};
    ///
    /// let file = Lakefile::parse("lakefile.toml", "name = \"a\"\n", LakeVersion::NEWEST).unwrap();
    /// let src = file.config().package.get("srcDir");
    /// assert_eq!(src, Some(&FieldValue::String(".".to_owned())));
    /// ```
    pub fn get(&self, name: &str) -> Option<&FieldValue> {
        self.values.iter().find(|(n, _)| *n == name).map(|(_, v)| v)
    }

    /// The fields and their values.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &FieldValue)> {
        self.values.iter().map(|(n, v)| (*n, v))
    }

    pub(crate) fn set(&mut self, name: &'static str, value: FieldValue) {
        match self.values.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = value,
            None => self.values.push((name, value)),
        }
    }
}

/// The value of a field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    /// A `Bool`.
    Bool(bool),
    /// An `Option Bool`.
    OptBool(Option<bool>),
    /// A `String`, a `FilePath`, a `BuildType` or a `Backend`.
    String(String),
    /// An `Option String` or an `Option FilePath`.
    OptString(Option<String>),
    /// An `Array String`, an `Array FilePath`, or build targets such as
    /// `needs`, which Lake gives as text.
    Strings(Vec<String>),
    /// A `Name`.
    Name(LeanName),
    /// An `Array Name`.
    Names(Vec<LeanName>),
    /// A `StdVer`.
    Version(StdVer),
    /// The `globs` of a library.
    Globs(Vec<Glob>),
    /// Lean options, such as `leanOptions`.
    Options(Vec<LeanOption>),
    /// A pattern, such as `versionTags`.
    Pattern(Pattern),
}

/// A module glob of a library.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Glob {
    /// The module, written `A.B`.
    One(LeanName),
    /// The modules under it, written `A.B.+`.
    Submodules(LeanName),
    /// The module and the modules under it, written `A.B.*`.
    AndSubmodules(LeanName),
}

impl fmt::Display for Glob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Glob::One(n) => write!(f, "{n}"),
            Glob::Submodules(n) => write!(f, "{n}.+"),
            Glob::AndSubmodules(n) => write!(f, "{n}.*"),
        }
    }
}

/// A Lean option, such as `autoImplicit = false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeanOption {
    /// The name of the option.
    pub name: LeanName,
    /// The value.
    pub value: OptionValue,
}

/// The value of a Lean option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionValue {
    /// A string.
    String(String),
    /// A boolean.
    Bool(bool),
    /// A natural number.
    Nat(u64),
}

/// A pattern of Lake: `StrPat` for `versionTags`, `PathPat` for the
/// `filter` of an input directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    /// Matches all: `"*"`.
    Star,
    /// A pattern that Lake makes from a function, by its name: `default`
    /// and `verLike` match a `v` and a digit.
    Preset(String),
    /// `{not = p}`.
    Not(Box<Pattern>),
    /// `{any = [p, ...]}`.
    Any(Vec<Pattern>),
    /// `{all = [p, ...]}`.
    All(Vec<Pattern>),
    /// One of these strings: `["a", "b"]`.
    Mem(Vec<String>),
    /// `{startsWith = "v"}`.
    StartsWith(String),
    /// `{endsWith = "-rc"}`.
    EndsWith(String),
    /// `{path = p}`: the normalized path matches.
    Path(Box<Pattern>),
    /// `{extension = p}`: the extension matches.
    Extension(Box<Pattern>),
    /// `{fileName = p}`: the file name matches.
    FileName(Box<Pattern>),
}

/// A `[[require]]` entry, `Dependency` of Lake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Require {
    /// The name of the package.
    pub name: LeanName,
    /// The Reservoir scope (Lake v4.10.0 and later).
    pub scope: String,
    /// The version.
    pub version: RequireVersion,
    /// Where the package comes from, if the entry says it.
    pub source: Option<Source>,
    /// `options`, sorted by key.
    pub options: Vec<(String, String)>,
}

/// The version of a `[[require]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequireVersion {
    /// No version.
    None,
    /// The text that Lake v4.10.0 to v4.31.0 keep: `version`, or else
    /// `git#` and `rev` if the entry has no source.
    Text(String),
    /// The parsed constraint of Lake v4.32.0 and later: `version`, or else
    /// `rev` as a git revision.
    Input(InputVer),
}

/// Where a required package comes from, `DependencySrc` of Lake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A directory.
    Path {
        /// The directory.
        dir: String,
        /// Copy the directory (Lake v4.35.0 and later).
        copy: bool,
    },
    /// A git repository.
    Git {
        /// The URL.
        url: String,
        /// The revision.
        rev: Option<String>,
        /// The directory of the package in the repository.
        sub_dir: Option<String>,
    },
}

/// A target of the package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The kind.
    pub kind: TargetKind,
    /// The name.
    pub name: LeanName,
    /// The fields that the Lake version knows for this kind.
    pub fields: Fields,
}

/// The kind of a target, in the order that Lake reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TargetKind {
    /// `[[lean_lib]]`.
    LeanLib,
    /// `[[lean_exe]]`.
    LeanExe,
    /// `[[input_file]]` (Lake v4.19.0 and later).
    InputFile,
    /// `[[input_dir]]` (Lake v4.19.0 and later).
    InputDir,
}

impl TargetKind {
    /// All kinds, in the order that Lake reads them.
    pub const ALL: [TargetKind; 4] = [
        TargetKind::LeanLib,
        TargetKind::LeanExe,
        TargetKind::InputFile,
        TargetKind::InputDir,
    ];

    /// The TOML key: `lean_lib`, `lean_exe`, `input_file` or `input_dir`.
    pub fn key(self) -> &'static str {
        match self {
            TargetKind::LeanLib => "lean_lib",
            TargetKind::LeanExe => "lean_exe",
            TargetKind::InputFile => "input_file",
            TargetKind::InputDir => "input_dir",
        }
    }
}

/// A `[[cache_service]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheService {
    /// The name.
    pub name: String,
    /// The kind and its endpoints. Lake removes one `/` at the end of
    /// each endpoint.
    pub kind: CacheKind,
}

/// The kind of a cache service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheKind {
    /// A Reservoir service.
    Reservoir {
        /// `apiEndpoint`.
        api_endpoint: String,
    },
    /// An S3 bucket.
    S3 {
        /// `artifactEndpoint`.
        artifact_endpoint: String,
        /// `revisionEndpoint`.
        revision_endpoint: String,
        /// `hasPackageScopes`.
        has_package_scopes: bool,
    },
}
