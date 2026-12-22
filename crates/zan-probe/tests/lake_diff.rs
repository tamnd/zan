//! Compare the probe with Lake itself, on real packages.
//!
//! For each package, Lake's `translate-config toml` writes the configuration
//! as Lake sees it, and the probe loads the same file. The test builds the
//! same TOML view from the probe output and compares the two. It also times
//! the warm cache hit.
//!
//! It needs a toolchain and a directory with one package in each
//! subdirectory, so it runs only when both are set:
//!
//! ```text
//! ZAN_PROBE_TOOLCHAIN=~/tc/lean-4.38.0-rc2-linux ZAN_PROBE_CORPUS=~/corpus \
//!   cargo test -p zan-probe --test lake_diff -- --ignored --nocapture
//! ```
//!
//! `ZAN_PROBE_TOOLS` keeps the built probe between runs. `ZAN_PROBE_TIMEOUT`
//! sets the time limit of one probe run in seconds, for a busy machine.
//! `ZAN_PROBE_ONLY` takes a list of package directory names, separated by
//! commas, and skips the other packages.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use zan_probe::{Limits, Probe, ProbeOutput, Request, Toolchain};

/// Lake writes option names with dots as bare keys in inline tables, for
/// example `leanOptions = {doc.verso = true, doc.verso.suggestions = false}`.
/// That is not valid TOML, because `doc.verso` is then a value and a table.
/// Quote each such key, so that it stays one name.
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

/// Write nested option tables with dotted names, as the probe does.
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
                    let v = if matches!(k.as_str(), "leanOptions" | "moreServerOptions" | "options")
                        && v.is_object()
                    {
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

/// Lake's view of a configuration, from `lake translate-config toml`.
fn lake_view(toolchain: &Path, pkg: &Path, file: &str) -> Map<String, Value> {
    let tmp = tempfile::tempdir().unwrap();
    fs::copy(pkg.join(file), tmp.path().join(file)).unwrap();
    let out = Command::new(toolchain.join("bin").join("lake"))
        .args(["translate-config", "toml", "lake-view.toml"])
        .current_dir(tmp.path())
        .env_remove("LEAN_PATH")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}: lake translate-config failed:\n{}",
        pkg.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = fs::read_to_string(tmp.path().join("lake-view.toml")).unwrap();
    let doc: toml_edit::DocumentMut = quote_dotted_inline_keys(&text).parse().unwrap();
    let Value::Object(mut view) = flatten_options(Value::Object(table_json(doc.as_table()))) else {
        unreachable!()
    };
    // The probe gives cache services by name only.
    view.remove("cache_service");
    // Lake escapes names with « » in TOML. The probe gives the plain name.
    if let Some(Value::Array(targets)) = view.get_mut("defaultTargets") {
        for t in targets {
            if let Value::String(s) = t {
                *s = s.replace(['«', '»'], "");
            }
        }
    }
    view
}

/// A `require` as Lake's `Dependency.toToml` writes it.
fn require_toml(r: &Value) -> Value {
    let mut t = Map::new();
    t.insert("name".into(), r["name"].clone());
    if r["scope"] != "" {
        t.insert("scope".into(), r["scope"].clone());
    }
    let (ver, src) = (&r["version"], &r["src"]);
    if !ver.is_null() {
        if ver["kind"] == "git" {
            if src["type"] == "git" && !src["rev"].is_null() {
                if src["rev"] != ver["rev"] {
                    t.insert(
                        "version".into(),
                        format!("git#{}", ver["rev"].as_str().unwrap()).into(),
                    );
                }
            } else {
                t.insert("rev".into(), ver["rev"].clone());
            }
        } else {
            t.insert("version".into(), ver["range"].clone());
        }
    }
    if src["type"] == "path" {
        t.insert("path".into(), src["dir"].clone());
        if src["copy"] == true {
            t.insert("copy".into(), true.into());
        }
    } else if src["type"] == "git" {
        t.insert("git".into(), src["url"].clone());
        for (from, to) in [("rev", "rev"), ("subDir", "subDir")] {
            if !src[from].is_null() {
                t.insert(to.into(), src[from].clone());
            }
        }
    }
    if r["options"].as_object().is_some_and(|o| !o.is_empty()) {
        t.insert("options".into(), r["options"].clone());
    }
    Value::Object(t)
}

/// The same view, made from the probe output.
fn probe_view(out: &ProbeOutput) -> Map<String, Value> {
    let json = out.json();
    let mut view = out.package().clone();
    let non_empty = |k: &str| json[k].as_array().is_some_and(|a| !a.is_empty());
    if non_empty("default_targets") {
        view.insert("defaultTargets".into(), json["default_targets"].clone());
    }
    if non_empty("requires") {
        let reqs = json["requires"]
            .as_array()
            .unwrap()
            .iter()
            .map(require_toml);
        view.insert("require".into(), Value::Array(reqs.collect()));
    }
    for (k, key) in [
        ("lean_libs", "lean_lib"),
        ("lean_exes", "lean_exe"),
        ("input_files", "input_file"),
        ("input_dirs", "input_dir"),
    ] {
        if non_empty(k) {
            view.insert(key.into(), json[k].clone());
        }
    }
    view
}

fn config_file(pkg: &Path) -> Option<&'static str> {
    ["lakefile.lean", "lakefile.toml"]
        .into_iter()
        .find(|f| pkg.join(f).is_file())
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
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
#[ignore = "needs ZAN_PROBE_TOOLCHAIN and ZAN_PROBE_CORPUS"]
#[allow(clippy::print_stderr)]
fn same_configuration_as_lake() {
    let (Some(tc), Some(corpus)) = (
        std::env::var_os("ZAN_PROBE_TOOLCHAIN"),
        std::env::var_os("ZAN_PROBE_CORPUS"),
    ) else {
        return;
    };
    let tc = PathBuf::from(tc);
    let toolchain = Toolchain::open(&tc).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let tools =
        std::env::var_os("ZAN_PROBE_TOOLS").map_or_else(|| tmp.path().join("tools"), PathBuf::from);

    let start = Instant::now();
    let program = Probe::new(&tools, tmp.path()).program(&toolchain).unwrap();
    eprintln!(
        "probe {} ready in {:.1?}",
        program.display(),
        start.elapsed()
    );

    let mut limits = Limits::default();
    if let Some(secs) = std::env::var("ZAN_PROBE_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        limits.timeout = Duration::from_secs(secs);
    }
    let only: Option<Vec<String>> = std::env::var("ZAN_PROBE_ONLY")
        .ok()
        .map(|s| s.split(',').map(str::to_owned).collect());

    let mut pkgs: Vec<PathBuf> = fs::read_dir(&corpus)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    pkgs.sort();
    let mut failed = Vec::new();
    for pkg in &pkgs {
        let Some(file) = config_file(pkg) else {
            continue;
        };
        let name = pkg.file_name().unwrap().to_string_lossy();
        if only
            .as_ref()
            .is_some_and(|only| !only.iter().any(|o| *o == name))
        {
            continue;
        }
        let cache = tmp.path().join("cache").join(&*name);
        let probe = Probe::new(&tools, &cache).limits(limits);
        let req = Request::new(pkg, file);

        let start = Instant::now();
        let loaded = match probe.load(&toolchain, &req) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("{name}: probe failed: {}", e.to_diagnostic().message());
                failed.push(name.into_owned());
                continue;
            }
        };
        let cold = start.elapsed();
        let start = Instant::now();
        let lake = lake_view(&tc, pkg, file);
        let lake_time = start.elapsed();

        let warm = median(
            (0..21)
                .map(|_| {
                    let start = Instant::now();
                    let hit = probe.load(&toolchain, &req).unwrap();
                    assert!(!hit.fresh, "{name}: no cache hit");
                    start.elapsed()
                })
                .collect(),
        );

        let probe_view = probe_view(&loaded.output);
        let same = Value::Object(lake.clone()) == Value::Object(probe_view.clone());
        eprintln!(
            "{name} ({file}): {} | probe {cold:.2?} | lake {lake_time:.2?} | warm hit {warm:.2?} | {} requires",
            if same { "same" } else { "DIFFERENT" },
            loaded.output.requires().len(),
        );
        if !same {
            let keys: std::collections::BTreeSet<&String> =
                lake.keys().chain(probe_view.keys()).collect();
            for k in keys {
                if lake.get(k) != probe_view.get(k) {
                    eprintln!(
                        "  {k}:\n    lake  {:?}\n    probe {:?}",
                        lake.get(k),
                        probe_view.get(k)
                    );
                }
            }
            failed.push(name.into_owned());
        }
    }
    assert_eq!(failed, Vec::<String>::new(), "different from Lake");
}
