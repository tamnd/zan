//! The fields of the configurations of Lake, the Lake versions that have
//! them, their defaults and their decoders.
//!
//! The sources are `Lake/Config/*Config.lean` and `Lake/Load/Toml.lean`
//! of each Lean release from v4.8.0 (Apache-2.0). `since` is the first
//! minor version of Lean 4 with the field and `until` the first without it.

use crate::decode::{Ctx, R};
use crate::lean_name::{LeanName, NamePart};
use crate::model::{FieldValue, Fields, Glob, LeanOption, OptionValue, Pattern};
use crate::name::{is_id_first, is_id_rest};
use crate::toml::{Node, Table, Value};
use crate::ver::StdVer;

/// The type of a field, with its default.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Ty {
    Bool(bool),
    OptBool,
    Str(&'static str),
    OptStr,
    Strs(&'static [&'static str]),
    Names,
    BuildType,
    Backend,
    Version,
    VersionTags,
    PathPat,
    Options,
    /// Build targets (`PartialBuildKey`), kept as text.
    Keys,
    /// The `roots` of a library: names, with the library name by default.
    Roots,
    Globs,
    LibName,
    /// The `defaultFacets` of a library.
    Facets,
    /// The `root` of an executable: a name, the executable name by default.
    ExeRoot,
    ExeName,
    /// The `path` of an input file or directory.
    InputPath,
    /// A name, anonymous by default.
    Name,
}

/// A field of a configuration.
#[derive(Debug)]
pub(crate) struct Field {
    pub(crate) name: &'static str,
    /// Other keys for the field, from Lake v4.19.0.
    pub(crate) aliases: &'static [&'static str],
    pub(crate) ty: Ty,
    pub(crate) since: u32,
    pub(crate) until: u32,
}

const fn f(name: &'static str, ty: Ty, since: u32) -> Field {
    Field {
        name,
        aliases: &[],
        ty,
        since,
        until: u32::MAX,
    }
}

const fn alias(name: &'static str, aliases: &'static [&'static str], ty: Ty, since: u32) -> Field {
    Field {
        name,
        aliases,
        ty,
        since,
        until: u32::MAX,
    }
}

const fn until(name: &'static str, ty: Ty, since: u32, until: u32) -> Field {
    Field {
        name,
        aliases: &[],
        ty,
        since,
        until,
    }
}

/// `LeanConfig`, in the order of the decoder before v4.19.0.
pub(crate) const LEAN: &[Field] = &[
    f("buildType", Ty::BuildType, 8),
    f("backend", Ty::Backend, 8),
    f("platformIndependent", Ty::OptBool, 8),
    f("leanOptions", Ty::Options, 8),
    f("moreServerOptions", Ty::Options, 8),
    f("moreLeanArgs", Ty::Strs(&[]), 8),
    f("weakLeanArgs", Ty::Strs(&[]), 8),
    f("moreLeancArgs", Ty::Strs(&[]), 8),
    f("weakLeancArgs", Ty::Strs(&[]), 8),
    f("moreLinkArgs", Ty::Strs(&[]), 8),
    f("weakLinkArgs", Ty::Strs(&[]), 8),
    f("moreLinkObjs", Ty::Keys, 19),
    f("moreLinkLibs", Ty::Keys, 19),
    f("dynlibs", Ty::Keys, 19),
    f("plugins", Ty::Keys, 19),
    f("requiresModuleSystem", Ty::Bool(false), 33),
    f("allowNonModules", Ty::Bool(false), 33),
    f("precompileImports", Ty::Bool(false), 35),
];

/// `PackageConfig` without `LeanConfig` and `WorkspaceConfig`.
pub(crate) const PACKAGE: &[Field] = &[
    f("precompileModules", Ty::Bool(false), 8),
    alias(
        "moreGlobalServerArgs",
        &["moreServerArgs"],
        Ty::Strs(&[]),
        8,
    ),
    f("srcDir", Ty::Str("."), 8),
    f("buildDir", Ty::Str(".lake/build"), 8),
    f("leanLibDir", Ty::Str("lib/lean"), 8),
    f("nativeLibDir", Ty::Str("lib"), 8),
    f("binDir", Ty::Str("bin"), 8),
    f("irDir", Ty::Str("ir"), 8),
    alias("releaseRepo", &["releaseRepo?"], Ty::OptStr, 8),
    alias("buildArchive", &["buildArchive?"], Ty::OptStr, 8),
    f("preferReleaseBuild", Ty::Bool(false), 8),
    alias("testDriver", &["testRunner"], Ty::Str(""), 9),
    f("testDriverArgs", Ty::Strs(&[]), 9),
    f("lintDriver", Ty::Str(""), 9),
    f("lintDriverArgs", Ty::Strs(&[]), 9),
    f("version", Ty::Version, 12),
    f("versionTags", Ty::VersionTags, 12),
    f("description", Ty::Str(""), 12),
    f("keywords", Ty::Strs(&[]), 12),
    f("homepage", Ty::Str(""), 12),
    f("license", Ty::Str(""), 12),
    f("licenseFiles", Ty::Strs(&["LICENSE"]), 12),
    f("readmeFile", Ty::Str("README.md"), 12),
    f("reservoir", Ty::Bool(true), 12),
    until("manifestFile", Ty::OptStr, 19, 30),
    f("extraDepTargets", Ty::Names, 19),
    f("bootstrap", Ty::Bool(false), 20),
    alias(
        "enableArtifactCache",
        &["enableArtifactCache?"],
        Ty::OptBool,
        22,
    ),
    f("libPrefixOnWindows", Ty::Bool(false), 23),
    until("restoreAllArtifacts", Ty::Bool(false), 25, 30),
    alias(
        "restoreAllArtifacts",
        &["restoreAllArtifacts?"],
        Ty::OptBool,
        30,
    ),
    f("allowImportAll", Ty::Bool(false), 25),
    f("fixedToolchain", Ty::Bool(false), 30),
    alias("builtinLint", &["builtinLint?"], Ty::OptBool, 31),
    f("checks", Ty::Names, 35),
    alias(
        "downloadCacheService",
        &["downloadCacheService?"],
        Ty::OptStr,
        37,
    ),
];

/// `testRunner` of Lake v4.8.0: a name in the root table, which Lake reads
/// after `defaultTargets`.
pub(crate) const OLD_TEST_RUNNER: &[Field] = &[until("testRunner", Ty::Name, 8, 9)];

/// `WorkspaceConfig`.
pub(crate) const WORKSPACE: &[Field] = &[f("packagesDir", Ty::Str(".lake/packages"), 8)];

/// `LeanLibConfig` without `LeanConfig`.
pub(crate) const LEAN_LIB: &[Field] = &[
    f("srcDir", Ty::Str("."), 8),
    f("roots", Ty::Roots, 8),
    f("globs", Ty::Globs, 8),
    f("libName", Ty::LibName, 8),
    f("precompileModules", Ty::Bool(false), 8),
    f("defaultFacets", Ty::Facets, 8),
    f("needs", Ty::Keys, 19),
    f("extraDepTargets", Ty::Names, 19),
    f("libPrefixOnWindows", Ty::Bool(false), 23),
    f("allowImportAll", Ty::Bool(false), 25),
    f("precompileLibrary", Ty::Bool(false), 35),
];

/// `LeanExeConfig` without `LeanConfig`.
pub(crate) const LEAN_EXE: &[Field] = &[
    f("srcDir", Ty::Str("."), 8),
    f("root", Ty::ExeRoot, 8),
    f("exeName", Ty::ExeName, 8),
    f("supportInterpreter", Ty::Bool(false), 8),
    f("needs", Ty::Keys, 19),
    f("extraDepTargets", Ty::Names, 19),
];

/// `InputFileConfig`.
pub(crate) const INPUT_FILE: &[Field] =
    &[f("path", Ty::InputPath, 19), f("text", Ty::Bool(false), 19)];

/// `CacheServiceReservoirConfig` (Lake v4.37.0 and later).
pub(crate) const CACHE_RESERVOIR: &[Field] = &[f("apiEndpoint", Ty::Str(""), 37)];

/// `CacheServiceS3Config` (Lake v4.37.0 and later).
pub(crate) const CACHE_S3: &[Field] = &[
    f("artifactEndpoint", Ty::Str(""), 37),
    f("revisionEndpoint", Ty::Str(""), 37),
    f("hasPackageScopes", Ty::Bool(true), 37),
];

/// `InputDirConfig`.
pub(crate) const INPUT_DIR: &[Field] = &[
    f("path", Ty::InputPath, 19),
    f("text", Ty::Bool(false), 19),
    f("filter", Ty::PathPat, 19),
];

impl Field {
    fn active(&self, cx: &Ctx) -> bool {
        cx.at_least(self.since) && (self.until == u32::MAX || !cx.at_least(self.until))
    }

    fn accepts(&self, key: &str, cx: &Ctx) -> bool {
        self.name == key || (cx.generic() && self.aliases.contains(&key))
    }
}

/// The fields of `groups` that the Lake version of `cx` has.
pub(crate) fn active<'a>(cx: &Ctx, groups: &[&'a [Field]]) -> Vec<&'a Field> {
    groups
        .iter()
        .flat_map(|g| g.iter())
        .filter(|f| f.active(cx))
        .collect()
}

/// True if a key of a table is a field of `fields`.
pub(crate) fn known(cx: &Ctx, fields: &[&Field], key: &str) -> bool {
    fields
        .iter()
        .any(|f| f.accepts(key, cx) || (f.name == "testDriver" && key == "testRunner"))
}

/// Decode the fields of a configuration table. `target` is the name of the
/// target, for the defaults that use it.
pub(crate) fn decode_fields(
    cx: &mut Ctx,
    t: &Table,
    fields: &[&Field],
    target: &LeanName,
) -> Fields {
    let mut out = Fields::default();
    for field in fields {
        out.set(field.name, default(cx, field.ty, target));
    }
    if cx.generic() {
        // `decodeTomlConfig`: the keys in the order of the file.
        for (key, v) in &t.items {
            let Some(field) = fields.iter().find(|f| f.accepts(key, cx)) else {
                continue;
            };
            if let Ok(value) = decode_value(cx, field.ty, v) {
                if matches!(field.ty, Ty::Roots) && !t.contains("globs") {
                    out.set("globs", globs_of(&value));
                }
                out.set(field.name, value);
            }
        }
    } else {
        // The decoders before v4.19.0: the fields in a fixed order.
        for field in fields {
            if field.name == "testDriver" {
                old_test_driver(cx, t, &mut out);
                continue;
            }
            let Some(v) = t.get(field.name) else {
                if matches!(field.ty, Ty::Globs)
                    && let Some(roots) = out.get("roots")
                {
                    let globs = globs_of(roots);
                    out.set("globs", globs);
                }
                continue;
            };
            if let Ok(value) = decode_value(cx, field.ty, v) {
                out.set(field.name, value);
            } else if matches!(field.ty, Ty::Globs)
                && let Some(roots) = out.get("roots")
            {
                let globs = globs_of(roots);
                out.set("globs", globs);
            }
        }
    }
    out
}

/// `testDriver` before v4.19.0: `testRunner` if `testDriver` is empty.
fn old_test_driver(cx: &mut Ctx, t: &Table, out: &mut Fields) {
    let read = |cx: &mut Ctx, key: &str| match t.get(key) {
        Some(v) => cx.string(v).unwrap_or_default(),
        None => String::new(),
    };
    let runner = read(cx, "testRunner");
    let driver = read(cx, "testDriver");
    let value = if !runner.is_empty() && driver.is_empty() {
        runner
    } else {
        driver
    };
    out.set("testDriver", FieldValue::String(value));
}

fn globs_of(roots: &FieldValue) -> FieldValue {
    match roots {
        FieldValue::Names(names) => {
            FieldValue::Globs(names.iter().cloned().map(Glob::One).collect())
        }
        other => other.clone(),
    }
}

/// The default of a field.
fn default(cx: &Ctx, ty: Ty, target: &LeanName) -> FieldValue {
    match ty {
        Ty::Bool(b) => FieldValue::Bool(b),
        Ty::OptBool => FieldValue::OptBool(None),
        Ty::Str(s) => FieldValue::String(s.to_owned()),
        Ty::OptStr => FieldValue::OptString(None),
        Ty::Strs(xs) => FieldValue::Strings(xs.iter().map(|&s| s.to_owned()).collect()),
        Ty::Keys => FieldValue::Strings(Vec::new()),
        Ty::Names => FieldValue::Names(Vec::new()),
        Ty::BuildType => FieldValue::String("release".to_owned()),
        Ty::Backend => FieldValue::String("default".to_owned()),
        Ty::Version => FieldValue::Version(StdVer::default()),
        Ty::VersionTags => FieldValue::Pattern(Pattern::Preset("default".to_owned())),
        Ty::PathPat => FieldValue::Pattern(Pattern::Star),
        Ty::Options => FieldValue::Options(Vec::new()),
        Ty::Roots => FieldValue::Names(vec![target.clone()]),
        Ty::Globs => FieldValue::Globs(vec![Glob::One(target.clone())]),
        Ty::LibName => FieldValue::String(if cx.at_least(30) {
            String::new()
        } else if cx.at_least(26) {
            target.mangle(false)
        } else if cx.at_least(19) {
            target.mangle(true)
        } else {
            target.plain()
        }),
        Ty::Facets => FieldValue::Names(vec![if cx.generic() {
            LeanName::parse("lean_lib.leanArts")
        } else {
            LeanName::simple("leanArts")
        }]),
        Ty::ExeRoot => FieldValue::Name(target.clone()),
        Ty::ExeName => FieldValue::String(target.with_sep("-")),
        Ty::InputPath => FieldValue::String(target.plain()),
        Ty::Name => FieldValue::Name(LeanName::default()),
    }
}

/// Decode the value of a field.
fn decode_value(cx: &mut Ctx, ty: Ty, v: &Node) -> R<FieldValue> {
    Ok(match ty {
        Ty::Bool(_) => FieldValue::Bool(cx.bool(v)?),
        Ty::OptBool => FieldValue::OptBool(Some(cx.bool(v)?)),
        Ty::Str(_) | Ty::LibName | Ty::ExeName | Ty::InputPath => FieldValue::String(cx.string(v)?),
        Ty::OptStr => FieldValue::OptString(Some(cx.string(v)?)),
        Ty::Strs(_) => FieldValue::Strings(cx.strings(v)?),
        Ty::Names | Ty::Roots => FieldValue::Names(cx.names(v)?),
        Ty::Name | Ty::ExeRoot => FieldValue::Name(cx.name(v)?),
        Ty::BuildType => FieldValue::String(one_of(
            cx,
            v,
            &["debug", "relWithDebInfo", "minSizeRel", "release"],
            "expected one of 'debug', 'relWithDebInfo', 'minSizeRel', 'release'",
        )?),
        Ty::Backend => FieldValue::String(one_of(
            cx,
            v,
            &["c", "llvm", "default"],
            "expected one of 'c', 'llvm', or 'default'",
        )?),
        Ty::Version => {
            let text = cx.string(v)?;
            match StdVer::parse(&text) {
                Ok(ver) => FieldValue::Version(ver),
                Err(e) => return cx.fail(v.pos, e),
            }
        }
        Ty::VersionTags => FieldValue::Pattern(if cx.generic() {
            pattern(cx, v, PatKind::Str, true)?
        } else {
            old_str_pat(cx, v)?
        }),
        Ty::PathPat => FieldValue::Pattern(pattern(cx, v, PatKind::Path, false)?),
        Ty::Options => FieldValue::Options(lean_options(cx, v)?),
        Ty::Keys => FieldValue::Strings(cx.array_of(v, |cx, v| {
            let text = cx.string(v)?;
            build_key(&text).or_else(|e| cx.fail(v.pos, e))
        })?),
        Ty::Globs => FieldValue::Globs(cx.array_or_one(v, |cx, v| {
            let text = cx.string(v)?;
            match glob(&text) {
                Some(g) => Ok(g),
                None => cx.fail(v.pos, "expected glob"),
            }
        })?),
        Ty::Facets => {
            let names = cx.names(v)?;
            let kind = LeanName::simple("lean_lib");
            FieldValue::Names(if cx.generic() {
                names.iter().map(|n| kind.join(n)).collect()
            } else {
                names
            })
        }
    })
}

fn one_of(cx: &mut Ctx, v: &Node, words: &[&str], msg: &str) -> R<String> {
    let text = cx.string(v)?;
    if words.contains(&text.as_str()) {
        Ok(text)
    } else {
        cx.fail(v.pos, msg)
    }
}

/// `decodeLeanOptions`: an array of options, or a table whose nested
/// tables make dotted names.
fn lean_options(cx: &mut Ctx, v: &Node) -> R<Vec<LeanOption>> {
    match &v.value {
        Value::Array(vs) => cx.array(vs, lean_option),
        Value::Table(t) => {
            let mut out = Vec::new();
            let mut failed = false;
            let start = cx.errs.len();
            for (k, v) in &t.items {
                options_aux(cx, v, &LeanName::simple(k), &mut out, &mut failed);
            }
            if !cx.generic() {
                // Before v4.19.0 `mergeErrors` puts the errors of a later
                // value first. Each value gives one error or none.
                cx.errs[start..].reverse();
            }
            if failed { Err(()) } else { Ok(out) }
        }
        _ => cx.fail(v.pos, "expected array or table"),
    }
}

/// `decodeLeanOptionsAux`. From v4.19.0 to v4.36 the first error stops it.
fn options_aux(
    cx: &mut Ctx,
    v: &Node,
    key: &LeanName,
    out: &mut Vec<LeanOption>,
    failed: &mut bool,
) {
    if let Value::Table(t) = &v.value {
        for (k, v) in &t.items {
            options_aux(cx, v, &key.join(&LeanName::simple(k)), out, failed);
        }
        return;
    }
    if *failed && cx.stops() {
        return;
    }
    match option_value(cx, v) {
        Ok(value) => out.push(LeanOption {
            name: key.clone(),
            value,
        }),
        Err(()) => *failed = true,
    }
}

fn option_value(cx: &mut Ctx, v: &Node) -> R<OptionValue> {
    match &v.value {
        Value::String(s) => Ok(OptionValue::String(s.clone())),
        Value::Boolean(b) => Ok(OptionValue::Bool(*b)),
        Value::Integer(i) if *i >= 0 => Ok(OptionValue::Nat(i.unsigned_abs())),
        _ => cx.fail(v.pos, "expected string, boolean, or nonnegative integer"),
    }
}

/// `LeanOption.decodeToml`: `[name, value]` or `{name, value}`.
fn lean_option(cx: &mut Ctx, v: &Node) -> R<LeanOption> {
    match &v.value {
        Value::Array(vs) if vs.len() == 2 => cx
            .ensure(|cx| {
                let name = cx.name(&vs[0]).ok();
                let value = option_value(cx, &vs[1]).ok();
                (name, value)
            })
            .map(|(name, value)| LeanOption {
                name: name.unwrap_or_default(),
                value: value.unwrap_or(OptionValue::Bool(false)),
            }),
        Value::Array(_) => cx.fail(v.pos, "expected array of size 2"),
        Value::Table(t) => cx
            .ensure(|cx| {
                let name = cx.decode(t, "name", v.pos, Ctx::name).ok();
                let value = cx.decode(t, "value", v.pos, option_value).ok();
                (name, value)
            })
            .map(|(name, value)| LeanOption {
                name: name.unwrap_or_default(),
                value: value.unwrap_or(OptionValue::Bool(false)),
            }),
        _ => cx.fail(v.pos, "expected array or table"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatKind {
    Str,
    Path,
}

/// `Pattern.decodeToml` of Lake v4.19.0 and later. Only `versionTags` has
/// presets.
fn pattern(cx: &mut Ctx, v: &Node, kind: PatKind, presets: bool) -> R<Pattern> {
    match &v.value {
        Value::String(s) if s == "*" => Ok(Pattern::Star),
        Value::Table(t) => {
            if let Some(name) = cx.decode_opt(t, "preset", Ctx::name)? {
                let known =
                    presets && (name.to_string() == "verLike" || name.to_string() == "default");
                if known {
                    return Ok(Pattern::Preset(name.to_string()));
                }
                return cx.fail(v.pos, format!("unknown preset '{name}'"));
            }
            descr(cx, v, t, kind)
        }
        _ => descr_coe(cx, v, kind),
    }
}

/// `PatternDescr.decodeToml`: `not`, `any`, `all`, or a pattern of the kind.
fn descr(cx: &mut Ctx, v: &Node, t: &Table, kind: PatKind) -> R<Pattern> {
    let sub = |cx: &mut Ctx, v: &Node| pattern(cx, v, kind, false);
    if let Some(p) = cx.decode_opt(t, "not", sub)? {
        return Ok(Pattern::Not(Box::new(p)));
    }
    if let Some(ps) = cx.decode_opt(t, "any", |cx, v| cx.array_of(v, sub))? {
        return Ok(Pattern::Any(ps));
    }
    if let Some(ps) = cx.decode_opt(t, "all", |cx, v| cx.array_of(v, sub))? {
        return Ok(Pattern::All(ps));
    }
    descr_coe(cx, v, kind)
}

/// `StrPatDescr.decodeToml` and `PathPatDescr.decodeToml`.
fn descr_coe(cx: &mut Ctx, v: &Node, kind: PatKind) -> R<Pattern> {
    let str_pat = |cx: &mut Ctx, v: &Node| pattern(cx, v, PatKind::Str, false);
    match (kind, &v.value) {
        (PatKind::Str, Value::Array(vs)) => Ok(Pattern::Mem(cx.array(vs, Ctx::string)?)),
        (PatKind::Str, Value::Table(t)) => {
            if let Some(s) = cx.decode_opt(t, "startsWith", Ctx::string)? {
                return Ok(Pattern::StartsWith(s));
            }
            if let Some(s) = cx.decode_opt(t, "endsWith", Ctx::string)? {
                return Ok(Pattern::EndsWith(s));
            }
            cx.fail(v.pos, "expected string pattern")
        }
        (PatKind::Str, _) => cx.fail(v.pos, "expected string pattern"),
        (PatKind::Path, Value::Table(t)) => {
            if let Some(p) = cx.decode_opt(t, "path", str_pat)? {
                return Ok(Pattern::Path(Box::new(p)));
            }
            if let Some(p) = cx.decode_opt(t, "extension", str_pat)? {
                return Ok(Pattern::Extension(Box::new(p)));
            }
            if let Some(p) = cx.decode_opt(t, "fileName", str_pat)? {
                return Ok(Pattern::FileName(Box::new(p)));
            }
            cx.fail(v.pos, "expected file path pattern")
        }
        (PatKind::Path, _) => cx.fail(v.pos, "expected file path pattern"),
    }
}

/// `StrPat.decodeToml` of Lake v4.12.0 to v4.18.0.
fn old_str_pat(cx: &mut Ctx, v: &Node) -> R<Pattern> {
    match &v.value {
        Value::Array(vs) => Ok(Pattern::Mem(cx.array(vs, Ctx::string)?)),
        Value::Table(t) => {
            if let Some(s) = cx.decode_opt(t, "startsWith", Ctx::string)? {
                return Ok(Pattern::StartsWith(s));
            }
            if let Some(name) = cx.decode_opt(t, "preset", Ctx::name)? {
                let text = name.to_string();
                if text == "verLike" || text == "default" {
                    return Ok(Pattern::Preset(text));
                }
                return cx.fail(v.pos, format!("unknown preset '{name}'"));
            }
            cx.fail(v.pos, "expected 'startsWith' or 'preset'")
        }
        _ => cx.fail(v.pos, "expected array or table"),
    }
}

/// `Glob.ofString?` of Lake: a name, then nothing, `.+` or `.*`.
pub(crate) fn glob(text: &str) -> Option<Glob> {
    let (rest, name) = take_name(text);
    if name.is_empty() {
        return None;
    }
    let name = LeanName::from_parts(name);
    if rest.is_empty() {
        return Some(Glob::One(name));
    }
    let mut chars = rest.chars();
    if chars.next() != Some('.') {
        return None;
    }
    match chars.next() {
        Some('+') => Some(Glob::Submodules(name)),
        Some('*') => Some(Glob::AndSubmodules(name)),
        _ => None,
    }
}

/// `takeName` of `Lake/Load/Toml.lean`: the longest name at the start of
/// the text and the text after it.
fn take_name(text: &str) -> (&str, Vec<NamePart>) {
    let mut parts = Vec::new();
    let Some((rest, part)) = take_part(text) else {
        return (text, parts);
    };
    parts.push(part);
    let mut rest = rest;
    while let Some(after_dot) = rest.strip_prefix('.') {
        match take_part(after_dot) {
            Some((next, part)) => {
                parts.push(part);
                rest = next;
            }
            None => break,
        }
    }
    (rest, parts)
}

/// `takeNamePart`. An escaped part leaves its `»` in the text, as Lake
/// does, so a glob with an escaped part is not valid.
fn take_part(text: &str) -> Option<(&str, NamePart)> {
    let c = text.chars().next()?;
    if c == '«' {
        let inner = &text[c.len_utf8()..];
        let end = inner.find('»')?;
        return Some((&inner[end..], NamePart::Str(inner[..end].to_owned())));
    }
    if is_id_first(c) {
        let end = text[c.len_utf8()..]
            .find(|c: char| !is_id_rest(c))
            .map_or(text.len(), |i| i + c.len_utf8());
        return Some((&text[end..], NamePart::Str(text[..end].to_owned())));
    }
    if c.is_ascii_digit() {
        let end = text
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len());
        let digits = text[..end].trim_start_matches('0');
        let digits = if digits.is_empty() { "0" } else { digits };
        return Some((&text[end..], NamePart::Num(digits.to_owned())));
    }
    None
}

/// `PartialBuildKey.parse` of Lake, given back as `PartialBuildKey.toString`.
pub(crate) fn build_key(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("ill-formed target: empty string".to_owned());
    }
    let mut parts = text.split(':');
    let mut out = key_target(parts.next().unwrap_or_default())?;
    for facet in parts {
        if facet.is_empty() {
            return Err("ill-formed target: empty facet".to_owned());
        }
        let facet = LeanName::legal_or_simple(facet);
        out = format!("{out}:{facet}");
    }
    Ok(out)
}

fn key_target(text: &str) -> Result<String, String> {
    let parts: Vec<&str> = text.split('/').collect();
    match parts.as_slice() {
        [target] => {
            if target.is_empty() {
                return Ok(String::new());
            }
            if let Some(pkg) = target.strip_prefix('@') {
                if pkg.is_empty() {
                    return Ok(String::new());
                }
                return Ok(format!("@{}", LeanName::legal_or_simple(pkg)));
            }
            if let Some(module) = target.strip_prefix('+') {
                if module.is_empty() {
                    return Err("ill-formed target: expected module name after '+'".to_owned());
                }
                return Ok(format!("+{}", LeanName::legal_or_simple(module)));
            }
            package_target(None, target)
        }
        [pkg, target] => {
            let pkg = pkg.strip_prefix('@').unwrap_or(pkg);
            if pkg.is_empty() {
                package_target(None, target)
            } else {
                package_target(Some(LeanName::legal_or_simple(pkg)), target)
            }
        }
        _ => Err("ill-formed target: too many '/'".to_owned()),
    }
}

fn package_target(pkg: Option<LeanName>, target: &str) -> Result<String, String> {
    if target.is_empty() {
        return Err(
            "ill-formed target: default package targets are not supported in partial build keys"
                .to_owned(),
        );
    }
    let (plus, target) = match target.strip_prefix('+') {
        Some(module) => ("+", LeanName::legal_or_simple(module)),
        None => ("", LeanName::legal_or_simple(target)),
    };
    Ok(match pkg {
        Some(pkg) => format!("{pkg}/{plus}{target}"),
        None => format!("{plus}{target}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_are_read_as_lake_reads_them() {
        assert_eq!(glob("Foo.Bar"), Some(Glob::One(LeanName::parse("Foo.Bar"))));
        assert_eq!(
            glob("Foo.+"),
            Some(Glob::Submodules(LeanName::parse("Foo")))
        );
        assert_eq!(
            glob("Foo.*"),
            Some(Glob::AndSubmodules(LeanName::parse("Foo")))
        );
        // Lake leaves the `»` of an escaped part, so these fail.
        assert_eq!(glob("«a-b»"), None);
        assert_eq!(glob("Foo.-"), None);
        assert_eq!(glob(""), None);
        assert_eq!(
            glob("Foo.1").map(|g| g.to_string()),
            Some("Foo.1".to_owned())
        );
    }

    #[test]
    fn build_keys_are_given_back_as_lake_prints_them() {
        let ok = |s: &str| build_key(s).unwrap();
        assert_eq!(ok("Foo"), "Foo");
        assert_eq!(ok("@pkg"), "@pkg");
        assert_eq!(ok("@"), "");
        assert_eq!(ok("+Mod.A"), "+Mod.A");
        assert_eq!(ok("@pkg/lib:static"), "pkg/lib:static");
        assert_eq!(ok("pkg/+M"), "pkg/+M");
        assert_eq!(ok("my-lib"), "«my-lib»");
        let err = |s: &str| build_key(s).unwrap_err();
        assert_eq!(err(""), "ill-formed target: empty string");
        assert_eq!(err("a:"), "ill-formed target: empty facet");
        assert_eq!(
            err("+"),
            "ill-formed target: expected module name after '+'"
        );
        assert_eq!(err("a/b/c"), "ill-formed target: too many '/'");
        assert_eq!(
            err("pkg/"),
            "ill-formed target: default package targets are not supported in partial build keys"
        );
    }
}
