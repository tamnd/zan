//! Ask Lake when the probe cannot run (spec 8.6.6).
//!
//! zan runs `lake translate-config toml <out>` of the toolchain. Lake loads
//! the configuration as it does for a build, then writes the declarative
//! part as TOML. zan converts the TOML to `zan-probe/1` JSON.
//!
//! Lake writes the compiled lakefile and its trace under `.lake` in the
//! package directory, and zan must not change that directory (spec 14.2.1).
//! So Lake runs in a new directory in the cache's `run/`, with a copy of the
//! configuration file and a symbolic link to each other entry of the
//! package directory, except `.lake`. A lakefile that reads its own files
//! still finds them. Only `__dir__` is different: it is the new directory.
//!
//! `translate-config` loads only the package's own configuration. It does
//! not read `lake-manifest.json` and does not load the dependencies. But
//! with `LAKE_SANDBOX=1`, the Lake of v4.38.0-rc2 (not of v4.37.0) runs each
//! command in a sandbox and runs `lake resolve-deps` first, which can write
//! the manifest and `lean-toolchain`. zan copies these two files into the
//! new directory in place of links, so that no write can go through to the
//! project.
//!
//! zan does not come here for a `lakefile.lean` with `LAKE_SANDBOX=1` (see
//! [`crate::check_unsandboxed`]), unless `LAKE_INADVISABLY_NO_SANDBOX=1`
//! turns the sandbox off again. For a `lakefile.toml` it does, and the
//! sandbox of Lake does not accept `-f`. So zan removes `LAKE_SANDBOX` for
//! this run.
//!
//! The output is partial. Lake's TOML has no scripts, custom targets, facets
//! or post-update hooks, so these fields are `null`. zan cannot see the
//! syntax of a `require` in a `lakefile.lean`, so no `require` is static.
//!
//! TOML has one `rev` key for the revision of a Git source and for a `git`
//! version, so one form of `require` comes back wrong. With
//! `require qux @ git "main" from git "https://example.com/qux"`, the source
//! has no revision, and Lake clones the default branch of the repository.
//! Lake writes `rev = "main"`, reads it back as the revision of the source,
//! and so zan clones `main`. The other forms give the same clone: a source
//! revision with no version comes back with the version `git#<rev>` as well,
//! and Lake and zan clone at the source revision.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value};
use zan_imports::Part;

use crate::cache::Cache;
use crate::error::{Error, tail};
use crate::run::{self, Limits};
use crate::toolchain::Toolchain;
use crate::{Request, RunFile, lean_path};

/// The top-level keys of Lake's TOML that are not package fields.
const NON_PACKAGE_KEYS: [&str; 7] = [
    "defaultTargets",
    "require",
    "cache_service",
    "lean_lib",
    "lean_exe",
    "input_file",
    "input_dir",
];

/// The keys whose values are tables of Lean options, with option names
/// such as `pp.unicode.fun` as keys.
const OPTION_KEYS: [&str; 3] = ["leanOptions", "moreServerOptions", "options"];

/// What Lake printed for one configuration.
#[derive(Debug)]
pub(crate) struct Translated {
    /// The TOML.
    pub(crate) toml: String,
    /// The end of Lake's standard error, then its standard output.
    pub(crate) messages: String,
}

/// A directory in `run/` that zan removes when it is done.
struct RunDir(PathBuf);

impl Drop for RunDir {
    fn drop(&mut self) {
        // This removes the links, not the files that they point to.
        zan_fs::clean_dir(&self.0);
    }
}

/// Run `lake translate-config toml` for the configuration of `req`.
pub(crate) fn translate(
    toolchain: &Toolchain,
    req: &Request,
    cache: &Cache,
    limits: Limits,
    slow: &mut dyn FnMut(),
) -> Result<Translated, Error> {
    let config_file = req.config_file();
    let Some(file_name) = config_file.file_name() else {
        return Err(Error::Request {
            message: format!("`{}` is not a file name", req.file.display()),
        });
    };
    // Lake runs in the new directory, so its output path must not be
    // relative.
    let base = cache.run_base()?;
    let base = std::path::absolute(&base).map_err(Error::io("find", &base))?;
    let dir = RunDir(base.clone());
    let out = RunFile(base.with_extension("toml"));
    fs::create_dir(&dir.0).map_err(Error::io("create", &dir.0))?;
    let copy = dir.0.join(file_name);
    fs::copy(&config_file, &copy).map_err(Error::io("copy", &config_file))?;
    link_entries(&req.package_dir(), &dir.0, file_name)?;

    let lake = toolchain.bin("lake");
    let mut cmd = Command::new(&lake);
    cmd.current_dir(&dir.0).arg("-f").arg(file_name);
    for (k, v) in &req.options {
        cmd.arg("-K").arg(format!("{k}={v}"));
    }
    cmd.args(["translate-config", "toml"]).arg(&out.0);
    // Only a `lakefile.toml` comes here with `LAKE_SANDBOX=1` alone. It has
    // no code, and Lake's sandbox refuses `-f`. With both variables set,
    // Lake has no sandbox, and the removal changes nothing.
    cmd.env_remove(crate::LAKE_SANDBOX);
    if let Some(path) = toolchain.path_env() {
        cmd.env("PATH", path);
    }
    if req.lean_path.is_empty() {
        cmd.env_remove("LEAN_PATH");
    } else {
        cmd.env("LEAN_PATH", lean_path(&req.lean_path)?);
    }

    let finished =
        run::run(cmd, limits, slow).map_err(|s| run::stopped_error(s, &lake, &config_file))?;
    let mut messages = tail(&finished.stderr);
    messages.push_str(&String::from_utf8_lossy(&finished.stdout));
    if !finished.status.success() {
        return Err(Error::Lake {
            file: config_file,
            status: finished.status.code(),
            stderr: messages,
        });
    }
    let toml = fs::read_to_string(&out.0).map_err(Error::io("read", &out.0))?;
    Ok(Translated { toml, messages })
}

/// The files that Lake writes when it resolves the dependencies. zan copies
/// them into the run directory, so that a write does not reach the project.
const COPIED: [&str; 2] = ["lake-manifest.json", "lean-toolchain"];

/// Link each entry of `pkg` into `dir`, except `.lake` and `skip`. The files
/// in [`COPIED`] are copies, not links.
///
/// A link that the system refuses is left out, for example on Windows
/// without the right to make links. Lake then does not see that entry. Most
/// lakefiles read no files, so this is rarely a problem.
fn link_entries(pkg: &Path, dir: &Path, skip: &OsStr) -> Result<(), Error> {
    let entries = fs::read_dir(pkg).map_err(Error::io("read", pkg))?;
    for entry in entries {
        let entry = entry.map_err(Error::io("read", pkg))?;
        let name = entry.file_name();
        if name == ".lake" || name == skip {
            continue;
        }
        let target = entry.path();
        let at = dir.join(&name);
        if COPIED.iter().any(|c| name == *c) && target.is_file() {
            fs::copy(&target, &at).map_err(Error::io("copy", &target))?;
        } else {
            let _ = symlink(&target, &at, target.is_dir());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path, _is_dir: bool) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path, is_dir: bool) -> std::io::Result<()> {
    if is_dir {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// `true` if each import of the lakefile is a module of the toolchain. The
/// cache key then covers each input, so zan can keep Lake's answer.
///
/// Lake does not tell zan which modules the lakefile loaded. For a lakefile
/// with a local import, zan cannot see when that module changes, so it
/// asks Lake each time.
pub(crate) fn imports_in_toolchain(req: &Request, lakefile: &[u8], toolchain: &Toolchain) -> bool {
    if req.file.extension() == Some(OsStr::new("toml")) {
        return true;
    }
    let Ok(text) = std::str::from_utf8(lakefile) else {
        return false;
    };
    let Ok(header) = zan_imports::parse(text) else {
        return false;
    };
    let lib = toolchain.lib_dir();
    header
        .imports
        .iter()
        .all(|i| olean_path(&lib, i.module.parts()).is_some_and(|p| p.is_file()))
}

/// The `.olean` file of a module in `lib`: `Lake/Util.olean` for
/// `Lake.Util`.
fn olean_path(lib: &Path, parts: &[Part]) -> Option<PathBuf> {
    let (last, rest) = parts.split_last()?;
    let text = |p: &Part| match p {
        Part::Str(s) | Part::Num(s) => s.clone(),
    };
    let mut path = lib.to_path_buf();
    for p in rest {
        path.push(text(p));
    }
    path.push(format!("{}.olean", text(last)));
    Some(path)
}

/// Convert Lake's TOML to `zan-probe/1` JSON.
pub(crate) fn to_json(toml: &str, githash: &str, req: &Request) -> Result<Vec<u8>, Error> {
    let bad = |message: String| Error::Output {
        message: format!("Lake's `translate-config` gave bad TOML: {message}"),
    };
    let doc: toml_edit::DocumentMut = quote_dotted_inline_keys(toml)
        .parse()
        .map_err(|e: toml_edit::TomlError| bad(e.to_string()))?;
    let Value::Object(top) = flatten_options(Value::Object(table_json(doc.as_table()))) else {
        return Err(bad("it is not a table".to_owned()));
    };
    let array = |k: &str| match top.get(k) {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => Value::Array(Vec::new()),
    };
    let is_toml = req.file.extension() == Some(OsStr::new("toml"));

    let package: Map<String, Value> = top
        .iter()
        .filter(|(k, _)| !NON_PACKAGE_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let requires = match top.get("require") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|r| require_json(r, is_toml).ok_or_else(|| bad(format!("bad `require`: {r}"))))
            .collect::<Result<Vec<_>, _>>()?,
        _ => Vec::new(),
    };
    let names = |k: &str| match top.get(k) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().or_else(|| v.get("name")?.as_str()))
            .map(Value::from)
            .collect(),
        _ => Vec::new(),
    };
    let options: Map<String, Value> = req
        .options
        .iter()
        .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
        .collect();

    let mut out = Map::new();
    out.insert("schema".into(), crate::SCHEMA.into());
    out.insert(
        "probe".into(),
        Value::Object(Map::from_iter([
            ("epoch".to_owned(), Value::from(crate::epoch::LAKE.number)),
            ("lean_githash".to_owned(), Value::from(githash)),
            ("via".to_owned(), Value::from("lake translate-config")),
        ])),
    );
    out.insert("partial".into(), Value::Bool(true));
    out.insert("package".into(), Value::Object(package));
    out.insert("requires".into(), Value::Array(requires));
    out.insert("lean_libs".into(), array("lean_lib"));
    out.insert("lean_exes".into(), array("lean_exe"));
    out.insert("input_files".into(), array("input_file"));
    out.insert("input_dirs".into(), array("input_dir"));
    for unknown in ["custom_targets", "facets", "scripts", "post_update_hooks"] {
        out.insert(unknown.into(), Value::Null);
    }
    out.insert(
        "cache_services".into(),
        Value::Array(names("cache_service")),
    );
    out.insert(
        "default_targets".into(),
        Value::Array(names("defaultTargets")),
    );
    out.insert(
        "inputs".into(),
        Value::Object(Map::from_iter([
            (
                "lakefile".to_owned(),
                Value::from(req.file.to_string_lossy()),
            ),
            ("imports".to_owned(), Value::Array(Vec::new())),
            ("options".to_owned(), Value::Object(options)),
        ])),
    );
    out.insert("lake_constants".into(), Value::Null);
    serde_json::to_vec(&Value::Object(out)).map_err(|e| bad(e.to_string()))
}

/// A `require` table as Lake's TOML decoder reads it, as probe JSON.
fn require_json(r: &Value, is_toml: bool) -> Option<Value> {
    let r = r.as_object()?;
    let opt_str = |t: &Map<String, Value>, k: &str| match t.get(k) {
        None => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => None,
    };
    let rev = opt_str(r, "rev")?;
    let src = if let Some(dir) = opt_str(r, "path")? {
        let copy = r.get("copy").map_or(Some(false), Value::as_bool)?;
        obj([
            ("type", "path".into()),
            ("dir", dir.into()),
            ("copy", copy.into()),
        ])
    } else if let Some(git) = r.get("git") {
        // `git` is a URL, or a table with `url` and `subDir`.
        let (url, sub_dir) = match git {
            Value::String(url) => (url.clone(), opt_str(r, "subDir")?),
            Value::Object(t) => (opt_str(t, "url")??, opt_str(t, "subDir")?),
            _ => return None,
        };
        obj([
            ("type", "git".into()),
            ("url", url.into()),
            ("rev", rev.clone().into()),
            ("subDir", sub_dir.into()),
        ])
    } else {
        Value::Null
    };
    let version = match (opt_str(r, "version")?, rev) {
        (Some(v), _) => match v.strip_prefix("git#") {
            Some(rev) => obj([("kind", "git".into()), ("rev", rev.into())]),
            None => obj([("kind", "ver".into()), ("range", v.into())]),
        },
        (None, Some(rev)) => obj([("kind", "git".into()), ("rev", rev.into())]),
        (None, None) => Value::Null,
    };
    let options = match r.get("options") {
        None => Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => return None,
    };
    Some(obj([
        ("name", r.get("name")?.as_str()?.into()),
        ("scope", opt_str(r, "scope")?.unwrap_or_default().into()),
        ("version", version),
        ("src", src),
        ("options", Value::Object(options)),
        ("static", is_toml.into()),
        ("pos", Value::Null),
    ]))
}

fn obj<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

fn value_json(v: &toml_edit::Value) -> Value {
    use toml_edit::Value as T;
    match v {
        T::String(s) => Value::from(s.value().clone()),
        T::Integer(i) => Value::from(*i.value()),
        T::Float(f) => Value::from(*f.value()),
        T::Boolean(b) => Value::from(*b.value()),
        T::Datetime(d) => Value::from(d.value().to_string()),
        T::Array(a) => Value::Array(a.iter().map(value_json).collect()),
        T::InlineTable(t) => Value::Object(
            t.iter()
                .map(|(k, v)| (k.to_owned(), value_json(v)))
                .collect(),
        ),
    }
}

fn table_json(t: &toml_edit::Table) -> Map<String, Value> {
    t.iter()
        .filter_map(|(k, item)| item_json(item).map(|v| (k.to_owned(), v)))
        .collect()
}

fn item_json(item: &toml_edit::Item) -> Option<Value> {
    match item {
        toml_edit::Item::None => None,
        toml_edit::Item::Value(v) => Some(value_json(v)),
        toml_edit::Item::Table(t) => Some(Value::Object(table_json(t))),
        toml_edit::Item::ArrayOfTables(a) => Some(Value::Array(
            a.iter().map(|t| Value::Object(table_json(t))).collect(),
        )),
    }
}

/// Make each table of Lean options flat: `{"pp": {"unicode": {"fun": true}}}`
/// becomes `{"pp.unicode.fun": true}`. Lake writes an option name as dotted
/// keys, and TOML reads dotted keys as nested tables.
fn flatten_options(v: Value) -> Value {
    fn flat(prefix: &str, v: Value, out: &mut Map<String, Value>) {
        match v {
            Value::Object(m) => {
                for (k, v) in m {
                    flat(&format!("{prefix}{k}."), v, out);
                }
            }
            v => {
                out.insert(prefix.trim_end_matches('.').to_owned(), v);
            }
        }
    }
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .map(|(k, v)| {
                    let v = if OPTION_KEYS.contains(&k.as_str()) && v.is_object() {
                        let mut out = Map::new();
                        flat("", v, &mut out);
                        Value::Object(out)
                    } else {
                        flatten_options(v)
                    };
                    (k, v)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(flatten_options).collect()),
        v => v,
    }
}

/// Quote each dotted key in an inline table.
///
/// Lake writes option names with dots as bare keys in inline tables, for
/// example `leanOptions = {doc.verso = true, doc.verso.suggestions = false}`.
/// That is not valid TOML, because `doc.verso` is then a value and a table.
/// A quoted key stays one name.
fn quote_dotted_inline_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut open: Vec<char> = Vec::new();
    let mut expect_key = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' | '\'' => {
                expect_key = false;
                out.push(c);
                while let Some(d) = chars.next() {
                    out.push(d);
                    if d == '\\' && c == '"' {
                        if let Some(e) = chars.next() {
                            out.push(e);
                        }
                    } else if d == c {
                        break;
                    }
                }
            }
            '{' | '[' => {
                open.push(c);
                expect_key = c == '{';
                out.push(c);
            }
            '}' | ']' => {
                open.pop();
                expect_key = false;
                out.push(c);
            }
            ',' => {
                expect_key = open.last() == Some(&'{');
                out.push(c);
            }
            c if c.is_whitespace() => out.push(c),
            c if expect_key => {
                expect_key = false;
                let mut key = String::from(c);
                while let Some(&d) = chars.peek() {
                    if d == '=' || d.is_whitespace() {
                        break;
                    }
                    key.push(d);
                    chars.next();
                }
                if key.contains('.') {
                    out.push('"');
                    out.push_str(&key);
                    out.push('"');
                } else {
                    out.push_str(&key);
                }
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "f0762daa887268d43a6198ba4c4eed7f8e3ad59b";

    const TOML: &str = r#"name = "mathlib"
testDriver = "MathlibTest"
defaultTargets = ["Mathlib", "«cache-x»"]

[leanOptions]
pp.unicode.fun = true
autoImplicit = false

[[require]]
name = "batteries"
scope = "leanprover-community"
git = "https://github.com/leanprover-community/batteries"
rev = "main"

[[require]]
name = "plausible"
scope = "leanprover-community"
version = "git#v4.38.0"
git = "https://github.com/leanprover-community/plausible"
rev = "v4.38.0-x"
subDir = "sub"

[[require]]
name = "local"
path = "../local"
copy = true
options = {doc.verso = "true"}

[[require]]
name = "aesop"
version = ">= 1.0"

[[lean_lib]]
name = "Mathlib"
leanOptions = {pp.proofs.withType = false, x = 1}

[[lean_exe]]
name = "cache"
root = "Cache.Main"

[[cache_service]]
name = "mathlib"
kind = "reservoir"
apiEndpoint = "https://example.com"
"#;

    fn convert(toml: &str, file: &str) -> Value {
        let req = Request::new("/w", file);
        serde_json::from_slice(&to_json(toml, HASH, &req).unwrap()).unwrap()
    }

    #[test]
    fn converts_lake_toml_to_partial_probe_output() {
        let json = convert(TOML, "lakefile.lean");
        let out = crate::ProbeOutput::parse(&serde_json::to_vec(&json).unwrap(), 0, HASH).unwrap();
        assert!(out.is_partial());
        assert_eq!(out.name(), Some("mathlib"));
        assert_eq!(out.package()["leanOptions"]["pp.unicode.fun"], true);
        assert!(!out.package().contains_key("require"));
        assert_eq!(out.default_targets(), ["Mathlib", "«cache-x»"]);
        assert_eq!(
            out.lean_libs()[0]["leanOptions"]["pp.proofs.withType"],
            false
        );
        assert_eq!(out.lean_exes()[0]["root"], "Cache.Main");
        assert_eq!(json["cache_services"], serde_json::json!(["mathlib"]));
        assert!(json["scripts"].is_null());

        let r = out.requires();
        assert_eq!(r.len(), 4);
        // Lake's decoder reads `rev` as the version when there is no
        // `version`.
        assert_eq!(r[0].version, Some(crate::Version::Git("main".into())));
        assert_eq!(
            r[0].source,
            Some(crate::Source::Git {
                url: "https://github.com/leanprover-community/batteries".into(),
                rev: Some("main".into()),
                sub_dir: None,
            })
        );
        assert_eq!(r[1].version, Some(crate::Version::Git("v4.38.0".into())));
        assert_eq!(
            r[1].source,
            Some(crate::Source::Git {
                url: "https://github.com/leanprover-community/plausible".into(),
                rev: Some("v4.38.0-x".into()),
                sub_dir: Some("sub".into()),
            })
        );
        assert_eq!(
            r[2].source,
            Some(crate::Source::Path {
                dir: "../local".into(),
                copy: true,
            })
        );
        assert_eq!(r[2].options["doc.verso"], "true");
        assert_eq!(r[3].version, Some(crate::Version::Range(">= 1.0".into())));
        assert_eq!(r[3].source, None);
        assert!(r.iter().all(|r| !r.is_static && r.position.is_none()));
    }

    #[test]
    fn names_keep_their_escapes() {
        // Lake writes `Name.toString`, so `«Http.lean»` has one part and
        // `Http.lean` has two. zan must keep them apart.
        for name in ["«Http.lean»", "Http.lean", "«doc-gen4»", "«monoid.space»"] {
            let toml = format!(
                "name = \"{name}\"\ndefaultTargets = [\"{name}\"]\n\n\
                 [[require]]\nname = \"{name}\"\npath = \"../d\"\n"
            );
            let json = convert(&toml, "lakefile.lean");
            assert_eq!(json["package"]["name"], name);
            assert_eq!(json["requires"][0]["name"], name);
            assert_eq!(json["default_targets"][0], name);
            assert_eq!(zan_lakefile::LeanName::parse(name).to_string(), name);
        }
        assert_eq!(
            zan_lakefile::LeanName::parse("«Http.lean»").parts().len(),
            1
        );
        assert_eq!(zan_lakefile::LeanName::parse("Http.lean").parts().len(), 2);
    }

    #[test]
    fn each_require_of_a_toml_file_is_static() {
        let json = convert("name = \"a\"\n[[require]]\nname = \"b\"\n", "lakefile.toml");
        assert_eq!(json["requires"][0]["static"], true);
        assert_eq!(json["requires"][0]["version"], Value::Null);
    }

    #[test]
    fn bad_toml_is_an_output_error() {
        let req = Request::new("/w", "lakefile.lean");
        let e = to_json("name = ", HASH, &req).unwrap_err();
        assert!(matches!(e, Error::Output { .. }));
        let e = to_json("[[require]]\nname = 1\n", HASH, &req).unwrap_err();
        assert!(e.to_string().contains("bad `require`"));
    }

    #[test]
    fn quotes_dotted_keys_in_inline_tables_only() {
        let text =
            "a.b = 1\nleanOptions = {doc.verso = true, x = [1.5, \"p.q\"], doc.verso.s = false}\n";
        assert_eq!(
            quote_dotted_inline_keys(text),
            "a.b = 1\nleanOptions = {\"doc.verso\" = true, x = [1.5, \"p.q\"], \"doc.verso.s\" = false}\n"
        );
    }

    #[test]
    fn finds_the_olean_of_a_module() {
        let lib = Path::new("lib");
        let name = zan_imports::Name::from_strs(["Lake", "Util", "a b"]);
        assert_eq!(
            olean_path(lib, name.parts()),
            Some(lib.join("Lake").join("Util").join("a b.olean"))
        );
        assert_eq!(olean_path(lib, &[]), None);
    }

    #[test]
    fn a_local_import_is_not_in_the_toolchain() {
        let root = tempfile::tempdir().unwrap();
        let lib = root.path().join("lib").join("lean");
        fs::create_dir_all(lib.join("Lake")).unwrap();
        for f in ["Init.olean", "Lake.olean", "Lake/Util.olean"] {
            fs::write(lib.join(f), b"").unwrap();
        }
        let toolchain = Toolchain::with_githash(root.path(), HASH);
        let req = Request::new("/w", "lakefile.lean");
        let ok = |text: &str| imports_in_toolchain(&req, text.as_bytes(), &toolchain);
        assert!(ok("import Lake\nimport Lake.Util\nopen Lake DSL\n"));
        assert!(!ok("import Lake\nimport Helpers\n"));
        assert!(imports_in_toolchain(
            &Request::new("/w", "lakefile.toml"),
            b"name = 1",
            &toolchain
        ));
    }

    #[cfg(unix)]
    #[test]
    fn links_each_entry_but_lake_and_the_lakefile() {
        let root = tempfile::tempdir().unwrap();
        let pkg = root.path().join("pkg");
        let dir = root.path().join("run");
        fs::create_dir_all(pkg.join(".lake")).unwrap();
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(pkg.join("lakefile.lean"), "x").unwrap();
        fs::write(pkg.join("VERSION"), "1").unwrap();
        fs::write(pkg.join("lake-manifest.json"), "{}").unwrap();
        fs::write(pkg.join("lean-toolchain"), "v4.38.0-rc2").unwrap();
        link_entries(&pkg, &dir, OsStr::new("lakefile.lean")).unwrap();
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["VERSION", "lake-manifest.json", "lean-toolchain", "src"]
        );
        assert_eq!(fs::read_to_string(dir.join("VERSION")).unwrap(), "1");

        // The manifest and the toolchain file are copies, so a write by
        // Lake stays in the run directory.
        for name in ["lake-manifest.json", "lean-toolchain"] {
            let meta = fs::symlink_metadata(dir.join(name)).unwrap();
            assert!(meta.is_file(), "{name} must be a copy");
        }
        fs::write(dir.join("lake-manifest.json"), "changed").unwrap();
        assert_eq!(
            fs::read_to_string(pkg.join("lake-manifest.json")).unwrap(),
            "{}"
        );
        assert!(
            fs::symlink_metadata(dir.join("VERSION"))
                .unwrap()
                .is_symlink()
        );

        // Removing the copy leaves the package as it was.
        drop(RunDir(dir.clone()));
        assert!(!dir.exists());
        assert!(pkg.join("src").is_dir());
        assert!(pkg.join("VERSION").is_file());
    }
}
