//! `loadTomlConfig` of Lake: the whole file, from the root table.
//!
//! Lake decodes the parts of the file in this order: the package name,
//! the package fields, the targets, `defaultTargets`, `[[cache_service]]`
//! (v4.37.0 and later) and `[[require]]`. Before v4.19.0 the libraries and
//! the executables are separate arrays with their own decoders.

use std::fmt;

use toml_edit::Document;

use crate::decode::{Ctx, R};
use crate::error::{DecodeError, LakefileError};
use crate::field::{
    self, CACHE_RESERVOIR, CACHE_S3, INPUT_DIR, INPUT_FILE, LEAN, LEAN_EXE, LEAN_LIB,
    OLD_TEST_RUNNER, PACKAGE, WORKSPACE,
};
use crate::lake::LakeVersion;
use crate::lean_name::{LeanName, NamePart};
use crate::model::{
    CacheKind, CacheService, Config, FieldValue, Require, RequireVersion, Source, Target,
    TargetKind,
};
use crate::toml::{self, Node, Table, Value};
use crate::unknown::{self, UnknownKey};
use crate::ver::InputVer;

/// A `lakefile.toml`: the document and what Lake reads from it.
///
/// `Display` gives the text that [`Lakefile::parse`] got, byte for byte.
/// The type keeps the text itself and not a `toml_edit` document: a
/// `toml_edit` document writes other bytes for some files. For example, it
/// puts `a.x` and `a.y` together in `{a.x = 1, b = 2, a.y = 3}`, and it
/// writes LF for CRLF.
///
/// ```
/// use zan_lakefile::{LakeVersion, Lakefile, LeanName};
///
/// let text = "name = \"hello\"\n\n[[require]]\nname = \"batteries\"\nscope = \"leanprover-community\"\nrev = \"main\"\n";
/// let file = Lakefile::parse("lakefile.toml", text, LakeVersion::new(36)).unwrap();
/// assert_eq!(file.config().name, LeanName::simple("hello"));
/// assert_eq!(file.config().requires[0].scope, "leanprover-community");
/// assert_eq!(file.to_string(), text);
/// ```
#[derive(Debug, Clone)]
pub struct Lakefile {
    pub(crate) file: String,
    pub(crate) lake: LakeVersion,
    pub(crate) text: String,
    pub(crate) config: Config,
    unknown: Vec<UnknownKey>,
}

impl Lakefile {
    /// Parse and decode `text` with the rules of the Lake release `lake`.
    /// `file` is the name that the errors give, such as `lakefile.toml`.
    ///
    /// # Errors
    ///
    /// [`LakefileError::Syntax`] if the text is not TOML, and
    /// [`LakefileError::Decode`] with all the errors of Lake if Lake cannot
    /// load the file.
    pub fn parse(file: &str, text: &str, lake: LakeVersion) -> Result<Lakefile, LakefileError> {
        let doc = Document::parse(text.to_owned()).map_err(|e| {
            let pos = e.span().map_or(0, |s| s.start);
            let (line, column) = toml::line_col(text, pos);
            LakefileError::Syntax {
                file: file.to_owned(),
                line,
                column,
                message: e.message().to_owned(),
            }
        })?;
        let root = toml::root(&doc);
        let mut cx = Ctx::new(lake);
        let config = load(&mut cx, &root);
        if !cx.errs.is_empty() {
            let errors = cx
                .errs
                .iter()
                .map(|e| {
                    let (line, column) = toml::line_col(text, e.pos);
                    DecodeError {
                        line,
                        column,
                        message: e.msg.clone(),
                    }
                })
                .collect();
            return Err(LakefileError::Decode {
                file: file.to_owned(),
                errors,
            });
        }
        let unknown = unknown::find(&cx, &root, text);
        Ok(Lakefile {
            file: file.to_owned(),
            lake,
            text: text.to_owned(),
            config,
            unknown,
        })
    }

    /// What Lake reads from the file.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The keys that Lake does not read. Lake ignores them with no
    /// message, so a key with a typing error has no effect.
    pub fn unknown_keys(&self) -> &[UnknownKey] {
        &self.unknown
    }
}

impl fmt::Display for Lakefile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// The groups of fields of a kind of target.
pub(crate) fn target_groups(kind: TargetKind) -> &'static [&'static [field::Field]] {
    match kind {
        TargetKind::LeanLib => &[LEAN_LIB, LEAN],
        TargetKind::LeanExe => &[LEAN_EXE, LEAN],
        TargetKind::InputFile => &[INPUT_FILE],
        TargetKind::InputDir => &[INPUT_DIR],
    }
}

/// The groups of fields of the package.
pub(crate) const PACKAGE_GROUPS: &[&[field::Field]] = &[PACKAGE, LEAN, WORKSPACE];

fn load(cx: &mut Ctx, root: &Table) -> Config {
    let name = cx
        .try_decode(root, "name", 0, Ctx::string)
        .map_or_else(LeanName::default, |s| LeanName::legal_or_simple(&s));
    let fields = field::active(cx, PACKAGE_GROUPS);
    let package = field::decode_fields(cx, root, &fields, &name);
    let mut config = Config {
        name,
        package,
        requires: Vec::new(),
        targets: Vec::new(),
        default_targets: Vec::new(),
        cache_services: Vec::new(),
    };
    config.targets = if cx.generic() {
        targets(cx, root, &config.name)
    } else {
        old_targets(cx, root)
    };
    config.default_targets = default_targets(cx, root);
    if !cx.at_least(9) {
        let fields = field::active(cx, &[OLD_TEST_RUNNER]);
        let runner = field::decode_fields(cx, root, &fields, &config.name);
        for (name, value) in runner.iter() {
            config.package.set(name, value.clone());
        }
    }
    if cx.at_least(37) {
        config.cache_services = cx.try_or(root, "cache_service", Vec::new(), cache_services);
    }
    config.requires = cx.try_or(root, "require", Vec::new(), |cx, v| {
        cx.array_of(v, |cx, v| {
            let t = cx.table(v)?;
            dependency(cx, t, v.pos)
        })
    });
    config
}

fn default_targets(cx: &mut Ctx, root: &Table) -> Vec<LeanName> {
    if cx.at_least(13) {
        cx.try_or(root, "defaultTargets", Vec::new(), Ctx::strings)
            .iter()
            .map(|s| LeanName::legal_or_simple(s))
            .collect()
    } else {
        cx.try_or(root, "defaultTargets", Vec::new(), Ctx::names)
    }
}

/// The name that the messages about targets give the package.
fn pretty_name(cx: &Ctx, name: &LeanName) -> String {
    if cx.at_least(30) {
        name.plain()
    } else if cx.at_least(27) {
        // The key name of the root package: the name and its index, 0.
        name.join(&LeanName::from_parts(vec![NamePart::Num("0".to_owned())]))
            .to_string()
    } else {
        name.to_string()
    }
}

/// `decodeTargetDecls` of Lake v4.19.0 and later.
fn targets(cx: &mut Ctx, root: &Table, pkg: &LeanName) -> Vec<Target> {
    let pretty = pretty_name(cx, pkg);
    let mut out: Vec<Target> = Vec::new();
    let mut exe_roots: Vec<(LeanName, LeanName)> = Vec::new();
    for kind in TargetKind::ALL {
        let Some(array) = root.get(kind.key()) else {
            continue;
        };
        let Ok(vals) = cx.value_array(array) else {
            continue;
        };
        for val in vals {
            let Ok(t) = cx.table(val) else {
                continue;
            };
            let Ok(name) = cx.decode(t, "name", 0, Ctx::string) else {
                continue;
            };
            let name = LeanName::legal_or_simple(&name);
            if let Some(orig) = out.iter().find(|t| t.name == name) {
                let msg = format!(
                    "{pretty}: target '{name}' was already defined as a '{}', but then redefined as a '{}'",
                    orig.kind.key(),
                    kind.key()
                );
                cx.log(val.pos, msg);
                continue;
            }
            let fields = field::active(cx, target_groups(kind));
            let fields = field::decode_fields(cx, t, &fields, &name);
            if kind == TargetKind::LeanExe
                && cx.at_least(30)
                && let Some(FieldValue::Name(root)) = fields.get("root")
            {
                if let Some((_, orig)) = exe_roots.iter().find(|(r, _)| r == root) {
                    let msg = format!(
                        "{pretty}: executable '{name}' has the same root module '{root}' as executable '{orig}'"
                    );
                    cx.log(val.pos, msg);
                } else {
                    exe_roots.push((root.clone(), name.clone()));
                }
            }
            out.push(Target { kind, name, fields });
        }
    }
    out
}

/// The `lean_lib` and `lean_exe` arrays of Lake before v4.19.0. Lake keeps
/// the first target of a name in each kind.
fn old_targets(cx: &mut Ctx, root: &Table) -> Vec<Target> {
    let mut out = Vec::new();
    for kind in [TargetKind::LeanLib, TargetKind::LeanExe] {
        let targets = cx.try_or(root, kind.key(), Vec::new(), |cx, v| {
            cx.array_of(v, |cx, v| {
                let t = cx.table(v)?;
                old_target(cx, t, v.pos, kind)
            })
        });
        let start = out.len();
        for target in targets {
            if !out[start..].iter().any(|t: &Target| t.name == target.name) {
                out.push(target);
            }
        }
    }
    out
}

fn old_target(cx: &mut Ctx, t: &Table, pos: usize, kind: TargetKind) -> R<Target> {
    cx.ensure(|cx| {
        let name = if kind == TargetKind::LeanLib {
            cx.try_decode(t, "name", pos, Ctx::name)
        } else {
            cx.try_decode(t, "name", pos, Ctx::legal_name)
        }
        .unwrap_or_default();
        let fields = field::active(cx, target_groups(kind));
        let fields = field::decode_fields(cx, t, &fields, &name);
        Target { kind, name, fields }
    })
}

/// `Dependency.decodeToml`.
fn dependency(cx: &mut Ctx, t: &Table, pos: usize) -> R<Require> {
    cx.ensure(|cx| {
        if !cx.at_least(10) {
            return old_dependency(cx, t, pos);
        }
        let name = cx
            .try_decode(t, "name", pos, Ctx::string)
            .map_or_else(LeanName::default, |s| LeanName::legal_or_simple(&s));
        let rev = cx.try_opt(t, "rev", Ctx::string);
        let source = if cx.at_least(32) {
            source(cx, t, rev.as_deref()).ok().flatten()
        } else {
            old_source(cx, t, rev.as_deref())
        };
        let scope = cx.try_or(t, "scope", String::new(), Ctx::string);
        let version = if cx.at_least(32) {
            RequireVersion::Input(input_ver(cx, t, rev.as_deref()).unwrap_or(InputVer::None))
        } else if let Some(text) = cx.try_opt(t, "version", Ctx::string) {
            RequireVersion::Text(text)
        } else {
            match rev {
                Some(rev) if source.is_none() => RequireVersion::Text(format!("git#{rev}")),
                _ => RequireVersion::None,
            }
        };
        let options = cx.try_or(t, "options", Vec::new(), Ctx::string_map);
        Require {
            name,
            scope,
            version,
            source,
            options,
        }
    })
}

/// `Dependency.decodeToml` of Lake v4.8.0 and v4.9.0. The name is a name,
/// the `rev` of a `git` table is in the table, and `source` is required
/// when there is no `path` and no `git`.
fn old_dependency(cx: &mut Ctx, t: &Table, pos: usize) -> Require {
    let name = cx.try_decode(t, "name", pos, Ctx::name).unwrap_or_default();
    let source = if let Some(dir) = cx.try_opt(t, "path", Ctx::string) {
        Some(Source::Path { dir, copy: false })
    } else if let Some(g) = t.get("git") {
        git(cx, t, g, None)
    } else {
        cx.try_decode(t, "source", pos, |cx, v| {
            let st = cx.table(v)?;
            dependency_src(cx, st, v.pos)
        })
    };
    let options = cx.try_or(t, "options", Vec::new(), Ctx::string_map);
    Require {
        name,
        scope: String::new(),
        version: RequireVersion::None,
        source,
        options,
    }
}

/// The `git` key of a `[[require]]`. `rev` is the outer `rev` from Lake
/// v4.10.0, and `None` before, when the `rev` of a table is in the table.
fn git(cx: &mut Ctx, t: &Table, g: &Node, rev: Option<&str>) -> Option<Source> {
    let old = !cx.at_least(10);
    match &g.value {
        Value::String(url) => Some(Source::Git {
            url: url.clone(),
            rev: if old {
                cx.try_opt(t, "rev", Ctx::string)
            } else {
                rev.map(str::to_owned)
            },
            sub_dir: cx.try_opt(t, "subDir", Ctx::string),
        }),
        Value::Table(inner) => {
            let url = cx
                .try_decode(inner, "url", g.pos, Ctx::string)
                .unwrap_or_default();
            let rev = if old {
                cx.try_opt(inner, "rev", Ctx::string)
            } else {
                rev.map(str::to_owned)
            };
            Some(Source::Git {
                url,
                rev,
                sub_dir: cx.try_opt(inner, "subDir", Ctx::string),
            })
        }
        _ => {
            cx.log(g.pos, "expected string or table");
            None
        }
    }
}

/// The source of a `[[require]]` in Lake v4.10.0 to v4.31.0.
fn old_source(cx: &mut Ctx, t: &Table, rev: Option<&str>) -> Option<Source> {
    if let Some(dir) = cx.try_opt(t, "path", Ctx::string) {
        Some(Source::Path { dir, copy: false })
    } else if let Some(g) = t.get("git") {
        git(cx, t, g, rev)
    } else {
        cx.try_opt(t, "source", |cx, v| {
            let st = cx.table(v)?;
            dependency_src(cx, st, v.pos)
        })
    }
}

/// The source of a `[[require]]` in Lake v4.32.0 and later.
fn source(cx: &mut Ctx, t: &Table, rev: Option<&str>) -> R<Option<Source>> {
    if let Some(dir) = cx.decode_opt(t, "path", Ctx::string)? {
        let copy = if cx.at_least(35) {
            cx.decode_opt(t, "copy", Ctx::bool)?.unwrap_or(false)
        } else {
            false
        };
        return Ok(Some(Source::Path { dir, copy }));
    }
    if let Some(g) = t.get("git") {
        if !matches!(g.value, Value::String(_) | Value::Table(_)) {
            return cx.fail(g.pos, "expected string or table");
        }
        return cx.ensure(|cx| git(cx, t, g, rev));
    }
    cx.decode_opt(t, "source", |cx, v| {
        let st = cx.table(v)?;
        dependency_src(cx, st, v.pos)
    })
}

/// `DependencySrc.decodeToml`: `{type = "path", dir}` or
/// `{type = "git", url, rev, subDir}`.
fn dependency_src(cx: &mut Ctx, t: &Table, pos: usize) -> R<Source> {
    let Some(ty) = t.get("type") else {
        return cx.fail(0, "missing required key: type");
    };
    match cx.string(ty)?.as_str() {
        "path" if cx.at_least(35) => cx.ensure(|cx| Source::Path {
            dir: cx.try_decode(t, "dir", 0, Ctx::string).unwrap_or_default(),
            copy: cx.try_or(t, "copy", false, Ctx::bool),
        }),
        "path" => Ok(Source::Path {
            dir: cx.decode(t, "dir", 0, Ctx::string)?,
            copy: false,
        }),
        "git" => cx.ensure(|cx| Source::Git {
            url: cx
                .try_decode(t, "url", pos, Ctx::string)
                .unwrap_or_default(),
            rev: cx.try_opt(t, "rev", Ctx::string),
            sub_dir: cx.try_opt(t, "subDir", Ctx::string),
        }),
        _ => cx.fail(ty.pos, "expected one of 'path' or 'git'"),
    }
}

/// The version of a `[[require]]` in Lake v4.32.0 and later.
fn input_ver(cx: &mut Ctx, t: &Table, rev: Option<&str>) -> R<InputVer> {
    if let Some(v) = t.get("version") {
        let text = cx.string(v)?;
        return match InputVer::parse(&text) {
            Ok(ver) => Ok(ver),
            Err(e) => cx.fail(v.pos, format!("invalid dependency version constraint: {e}")),
        };
    }
    Ok(match rev {
        Some(rev) => InputVer::Git(rev.to_owned()),
        None => InputVer::None,
    })
}

/// `CacheServiceMap.decodeToml` of Lake v4.37.0. A later service with the
/// same name replaces an earlier one.
fn cache_services(cx: &mut Ctx, v: &Node) -> R<Vec<CacheService>> {
    let vs = cx.value_array(v)?;
    let mut out = cx.ensure(|cx| {
        let mut map: Vec<CacheService> = Vec::new();
        for v in vs {
            let Ok(service) = cache_service(cx, v) else {
                continue;
            };
            map.retain(|s| s.name != service.name);
            map.push(service);
        }
        map
    })?;
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn cache_service(cx: &mut Ctx, v: &Node) -> R<CacheService> {
    let t = cx.table(v)?;
    let name = cx.decode(t, "name", v.pos, Ctx::string)?;
    let kind = match cx.decode_opt(t, "type", cache_kind)? {
        Some(kind) => kind,
        None => cx.decode(t, "kind", v.pos, cache_kind)?,
    };
    let fields = if kind == "s3" {
        CACHE_S3
    } else {
        CACHE_RESERVOIR
    };
    cx.ensure(|cx| {
        let active = field::active(cx, &[fields]);
        let cfg = field::decode_fields(cx, t, &active, &LeanName::default());
        let url = |cx: &mut Ctx, key: &str| {
            let url = match cfg.get(key) {
                Some(FieldValue::String(s)) => s.clone(),
                _ => String::new(),
            };
            endpoint(cx, &name, key, url, v.pos)
        };
        let kind = if kind == "s3" {
            CacheKind::S3 {
                artifact_endpoint: url(cx, "artifactEndpoint"),
                revision_endpoint: url(cx, "revisionEndpoint"),
                has_package_scopes: !matches!(
                    cfg.get("hasPackageScopes"),
                    Some(FieldValue::Bool(false))
                ),
            }
        } else {
            CacheKind::Reservoir {
                api_endpoint: url(cx, "apiEndpoint"),
            }
        };
        CacheService {
            name: name.clone(),
            kind,
        }
    })
}

fn cache_kind(cx: &mut Ctx, v: &Node) -> R<String> {
    let text = cx.string(v)?;
    if text == "reservoir" || text == "s3" {
        Ok(text)
    } else {
        cx.fail(v.pos, "expected one of 'reservoir' or 's3'")
    }
}

/// `validateUrl`: an endpoint must not be empty. Lake removes one `/` at
/// the end.
fn endpoint(cx: &mut Ctx, name: &str, key: &str, url: String, pos: usize) -> String {
    if url.is_empty() {
        cx.log(
            pos,
            format!("cache service `{name}` is missing required key `{key}`"),
        );
        return url;
    }
    match url.strip_suffix('/') {
        Some(s) => s.to_owned(),
        None => url,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_comes_back_byte_for_byte() {
        for text in [
            "name = \"a\"",
            "name = \"a\"\r\nsrcDir = \"src\"\r\n",
            "name = \"a\"\n[leanOptions]\npp.unicode.fun = true\nautoImplicit = false\npp.proofs = true\n",
        ] {
            let file = Lakefile::parse("lakefile.toml", text, LakeVersion::NEWEST).unwrap();
            assert_eq!(file.to_string(), text);
        }
    }

    #[test]
    fn syntax_errors_have_a_position() {
        let e = Lakefile::parse("lakefile.toml", "name = \"a\"\nx = \n", LakeVersion::NEWEST)
            .unwrap_err();
        let LakefileError::Syntax { line, column, .. } = e else {
            panic!("{e:?}");
        };
        assert_eq!((line, column), (2, 4));
    }

    #[test]
    fn defaults_change_with_the_release() {
        let text = "name = \"a\"\n[[lean_lib]]\nname = \"A\"\n";
        let new = Lakefile::parse("lakefile.toml", text, LakeVersion::new(37)).unwrap();
        let old = Lakefile::parse("lakefile.toml", text, LakeVersion::new(16)).unwrap();
        let facets = |f: &Lakefile| f.config().targets[0].fields.get("defaultFacets").cloned();
        assert_eq!(
            facets(&new),
            Some(FieldValue::Names(vec![LeanName::parse(
                "lean_lib.leanArts"
            )]))
        );
        assert_eq!(
            facets(&old),
            Some(FieldValue::Names(vec![LeanName::parse("leanArts")]))
        );
    }
}
