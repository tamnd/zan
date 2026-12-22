//! `zan-dev manifest-corpus`: write each manifest of a corpus again with
//! `zan-manifest` and compare the bytes (spec 08.3.8, test 1).
//!
//! The command finds each file named `lake-manifest.json` under a
//! directory, reads it, writes it in the format of its own `version`, and
//! compares the bytes with the file. It prints one line for each file that
//! is not the same, with the cause and the first line that is different,
//! and counts the causes at the end:
//!
//! ```text
//! axiommath/mmp/lake-manifest.json: same JSON, other layout: line 1: file `{` zan `{"version": "1.3.0",`
//! ```
//!
//! A file that Lake did not write, because a person or another tool edited
//! it, can be different without a bug in zan. The causes show which files
//! these are. Next to each manifest, a `lean-toolchain` file is optional;
//! when it is there, the command also counts how many manifests have the
//! version that the Lake of that toolchain writes.
//!
//! With `--expect DIR --as VERSION`, the command writes each manifest in
//! the format of `VERSION` and compares it with the file of the same path
//! under `DIR`, which real Lake wrote. A file `PATH.error` under `DIR` says
//! that Lake did not read the manifest.
//! `crates/zan-manifest/tests/fixtures/Writer.lean` makes such a directory.
//!
//! The corpus files are data. The command only reads and parses them.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use zan_manifest::json::{self, Value};
use zan_manifest::{Format, Manifest, Version};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "usage: zan-dev manifest-corpus DIR [--as VERSION [--expect DIR]]";

const MANIFEST: &str = "lake-manifest.json";

/// The longest part of a line that a difference shows.
const SHOW: usize = 60;

#[derive(Debug)]
struct Options {
    dir: PathBuf,
    format: Option<Format>,
    expect: Option<PathBuf>,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut dir = None;
    let mut format = None;
    let mut expect = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--as" => format = Some(format_of(value()?)?),
            "--expect" => expect = Some(PathBuf::from(value()?)),
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`\n{USAGE}").into());
            }
            other if dir.is_none() => dir = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument `{other}`\n{USAGE}").into()),
        }
    }
    if expect.is_some() && format.is_none() {
        return Err(format!("--expect needs --as\n{USAGE}").into());
    }
    Ok(Options {
        dir: dir.ok_or(USAGE)?,
        format,
        expect,
    })
}

/// The format of `--as`: `7` or a version such as `1.1.0`.
fn format_of(text: &str) -> Result<Format> {
    let version = if text == "7" {
        Version::new(0, 7, 0)
    } else {
        Version::parse(text)?
    };
    Format::of(&version).ok_or_else(|| format!("zan does not write version {text}").into())
}

/// The result for one manifest.
#[derive(Debug, PartialEq, Eq)]
enum Check {
    /// zan writes the same bytes.
    Same,
    /// zan writes other bytes, or cannot write the file.
    Different {
        /// The cause, as counted in the summary.
        cause: String,
        /// The fields and the first line that are different.
        detail: String,
    },
}

impl Check {
    fn different(cause: impl Into<String>, detail: impl Into<String>) -> Self {
        Check::Different {
            cause: cause.into(),
            detail: detail.into(),
        }
    }
}

/// Read a manifest, write it in a format, or in its own format, and
/// compare the bytes.
fn check(bytes: &[u8], format: Option<Format>) -> (Check, Option<Manifest>) {
    let manifest = match zan_manifest::parse(bytes) {
        Ok(manifest) => manifest,
        Err(e) => return (Check::different("zan cannot read it", e.to_string()), None),
    };
    let Some(format) = format.or_else(|| Format::of(&manifest.version)) else {
        let check = Check::different(
            "version that zan does not write",
            manifest.version.to_string(),
        );
        return (check, Some(manifest));
    };
    let text = manifest.to_text(format);
    if bytes == text.as_bytes() {
        return (Check::Same, Some(manifest));
    }
    // `parse` checked that the bytes are UTF-8.
    let file = String::from_utf8_lossy(bytes);
    let (cause, fields) = cause(&file, &manifest, format, &text);
    let mut detail = first_difference(&file, &text);
    if !fields.is_empty() {
        detail = format!("{fields}: {detail}");
    }
    (Check::different(cause, detail), Some(manifest))
}

/// The cause of a difference, and the fields that it concerns.
fn cause(file: &str, manifest: &Manifest, format: Format, text: &str) -> (String, String) {
    if file.contains("\r\n") && file.replace("\r\n", "\n") == text {
        return ("CRLF line ends".to_owned(), String::new());
    }
    if file.trim_end() == text.trim_end() {
        let cause = if file.ends_with('\n') {
            "white space at the end"
        } else {
            "no line feed at the end"
        };
        return (cause.to_owned(), String::new());
    }
    let Ok(value) = json::parse(file) else {
        return ("other".to_owned(), String::new());
    };
    let mut diff = Diff::default();
    diff.compare("", &value, &manifest.to_json(format));
    if diff.causes.is_empty() {
        return ("same JSON, other layout".to_owned(), String::new());
    }
    let causes: Vec<&str> = diff.causes.into_iter().collect();
    (causes.join(" + "), diff.fields.join(", "))
}

/// The differences between the JSON value of a file and the value that
/// zan writes.
#[derive(Debug, Default)]
struct Diff {
    causes: BTreeSet<&'static str>,
    fields: Vec<String>,
}

impl Diff {
    fn compare(&mut self, path: &str, file: &Value, zan: &Value) {
        let key = path.rsplit('.').next().unwrap_or(path);
        match (file, zan) {
            (Value::Object(file), Value::Object(zan)) => {
                for (k, v) in file {
                    let inner = join(path, k);
                    match zan.get(k) {
                        Some(w) => self.compare(&inner, v, w),
                        None => self.add("field dropped", format!("-{inner}")),
                    }
                }
                for k in zan.keys().filter(|k| !file.contains_key(*k)) {
                    self.add("missing field written", format!("+{}", join(path, k)));
                }
            }
            (Value::Array(file), Value::Array(zan)) if file.len() == zan.len() => {
                for (index, (v, w)) in file.iter().zip(zan).enumerate() {
                    self.compare(&format!("{path}[{index}]"), v, w);
                }
            }
            _ if file == zan => {}
            _ if path == "version" => self.add("version spelled another way", path.to_owned()),
            _ if key == "name" => self.add("name spelled another way", path.to_owned()),
            _ => self.add("value changed", path.to_owned()),
        }
    }

    fn add(&mut self, cause: &'static str, field: String) {
        self.causes.insert(cause);
        self.fields.push(field);
    }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

/// The first line that is different, such as ``line 3: file `[` zan `["a",` ``.
fn first_difference(file: &str, zan: &str) -> String {
    let mut file_lines = file.split('\n');
    let mut zan_lines = zan.split('\n');
    let mut number = 1;
    loop {
        match (file_lines.next(), zan_lines.next()) {
            (Some(a), Some(b)) if a == b => number += 1,
            (None, None) => return "no line is different".to_owned(),
            (a, b) => {
                return format!(
                    "line {number}: file {} zan {}",
                    show(a.unwrap_or("<end>")),
                    show(b.unwrap_or("<end>"))
                );
            }
        }
    }
}

/// A part of a line, with control characters escaped.
fn show(line: &str) -> String {
    let mut text = String::new();
    for c in line.chars().take(SHOW) {
        if c.is_control() {
            text.extend(c.escape_debug());
        } else {
            text.push(c);
        }
    }
    if line.chars().count() > SHOW {
        text.push_str("...");
    }
    format!("`{text}`")
}

/// The paths of the manifests under a directory, relative to it, with `/`
/// between the parts, in order. Symbolic links are not followed.
fn manifests(dir: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, rel)) = stack.pop() {
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let inner = join_rel(&rel, &name);
            if kind.is_dir() {
                stack.push((entry.path(), inner));
            } else if kind.is_file() && name == MANIFEST {
                found.push(inner);
            }
        }
    }
    found.sort();
    Ok(found)
}

fn join_rel(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_owned()
    } else {
        format!("{rel}/{name}")
    }
}

/// The counts that the command prints at the end.
#[derive(Debug, Default)]
struct Summary {
    manifests: usize,
    same: usize,
    causes: BTreeMap<String, usize>,
    toolchain: BTreeMap<&'static str, usize>,
}

impl Summary {
    fn print(&self, what: &str) {
        println!();
        println!("manifests: {}", self.manifests);
        println!("{what}: {}", self.same);
        let mut causes: Vec<_> = self.causes.iter().collect();
        causes.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        for (cause, count) in causes {
            println!("  {count:5}  {cause}");
        }
        if !self.toolchain.is_empty() {
            println!("version against the Lake of lean-toolchain:");
            for (what, count) in &self.toolchain {
                println!("  {count:5}  {what}");
            }
        }
    }
}

/// How the version of a manifest compares with the version that the Lake
/// of its toolchain writes.
fn against_toolchain(manifest: &Manifest, toolchain: Option<&str>) -> &'static str {
    let Some(lake) = toolchain.and_then(Format::of_toolchain) else {
        return "toolchain not in the table, or no lean-toolchain";
    };
    match Format::of(&manifest.version) {
        Some(file) if file == lake => "the version that this Lake writes",
        Some(file) if file < lake => "older than the version that this Lake writes",
        Some(_) => "newer than the version that this Lake writes",
        None => "older than version 7",
    }
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let options = parse_options(args)?;
    let files = manifests(&options.dir)?;
    if let (Some(expect), Some(format)) = (&options.expect, options.format) {
        return against_lake(&options.dir, expect, format, &files);
    }
    let mut summary = Summary::default();
    for rel in &files {
        let bytes = fs::read(options.dir.join(rel))?;
        let (check, manifest) = check(&bytes, options.format);
        summary.manifests += 1;
        match check {
            Check::Same => summary.same += 1,
            Check::Different { cause, detail } => {
                println!("{rel}: {cause}: {detail}");
                *summary.causes.entry(cause).or_default() += 1;
            }
        }
        if let Some(manifest) = manifest {
            let toolchain_file =
                rel.strip_suffix(MANIFEST).unwrap_or("").to_owned() + "lean-toolchain";
            let toolchain = fs::read_to_string(options.dir.join(toolchain_file)).ok();
            let what = against_toolchain(&manifest, toolchain.as_deref());
            *summary.toolchain.entry(what).or_default() += 1;
        }
    }
    summary.print("same bytes");
    Ok(())
}

/// Compare the output of zan in a format with the files that Lake wrote.
fn against_lake(dir: &Path, expect: &Path, format: Format, files: &[String]) -> Result<()> {
    let mut summary = Summary::default();
    for rel in files {
        let bytes = fs::read(dir.join(rel))?;
        let lake = fs::read(expect.join(rel)).ok();
        let lake_error = expect.join(format!("{rel}.error")).is_file();
        let zan = zan_manifest::parse(&bytes).map(|manifest| manifest.to_text(format));
        let cause = match (&zan, lake, lake_error) {
            (Ok(zan), Some(lake), _) if zan.as_bytes() == lake => None,
            (Err(_), None, true) => None,
            (Ok(zan), Some(lake), _) => Some((
                "zan writes other bytes than Lake",
                first_difference(&String::from_utf8_lossy(&lake), zan),
            )),
            (Ok(_), None, true) => Some(("Lake cannot read it, zan reads it", String::new())),
            (Err(e), Some(_), _) => Some(("zan cannot read it, Lake reads it", e.to_string())),
            (_, None, false) => Some(("no output of Lake", String::new())),
        };
        summary.manifests += 1;
        match cause {
            None => summary.same += 1,
            Some((cause, detail)) => {
                println!("{rel}: {cause}: {detail}");
                *summary.causes.entry(cause.to_owned()).or_default() += 1;
            }
        }
    }
    summary.print("same as Lake, or both cannot read it");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAKE: &str = r#"{"version": "1.1.0",
 "packagesDir": ".lake/packages",
 "packages":
 [{"url": "https://github.com/leanprover-community/batteries",
   "type": "git",
   "subDir": null,
   "scope": "leanprover-community",
   "rev": "8d2a2b4",
   "name": "batteries",
   "manifestFile": "lake-manifest.json",
   "inputRev": "main",
   "inherited": false,
   "configFile": "lakefile.toml"}],
 "name": "demo",
 "lakeDir": ".lake"}
"#;

    fn cause_of(text: &str) -> (String, String) {
        match check(text.as_bytes(), None).0 {
            Check::Same => ("same".to_owned(), String::new()),
            Check::Different { cause, detail } => (cause, detail),
        }
    }

    #[test]
    fn causes() {
        assert_eq!(cause_of(LAKE).0, "same");
        assert_eq!(cause_of(&LAKE.replace('\n', "\r\n")).0, "CRLF line ends");
        assert_eq!(cause_of(LAKE.trim_end()).0, "no line feed at the end");
        assert_eq!(cause_of(&format!("{LAKE}\n")).0, "white space at the end");
        let (cause, detail) = cause_of(&LAKE.replace(" \"packages\":\n [", " \"packages\": ["));
        assert_eq!(cause, "same JSON, other layout");
        assert!(
            detail.starts_with("line 3: file ` \"packages\": [{"),
            "{detail}"
        );
        assert!(detail.ends_with("...` zan ` \"packages\":`"), "{detail}");
        assert_eq!(
            cause_of(&LAKE.replace("   \"subDir\": null,\n", "")).1,
            "+packages[0].subDir: line 6: file `   \"scope\": \"leanprover-community\",` zan `   \"subDir\": null,`"
        );
        let edited = LAKE
            .replace("\"demo\"", "\"x\", \"note\": 1")
            .replace("\"batteries\",", "\"«batteries»\",");
        assert_eq!(
            cause_of(&edited).0,
            "field dropped + name spelled another way"
        );
        assert_eq!(
            cause_of(&LAKE.replace("\"1.1.0\"", "\"1.1.0-x\"")).0,
            "version spelled another way"
        );
        assert_eq!(
            cause_of(r#"{"version": 6, "packages": []}"#),
            (
                "version that zan does not write".to_owned(),
                "0.6.0".to_owned()
            )
        );
        assert_eq!(cause_of("{").0, "zan cannot read it");
    }

    #[test]
    fn toolchains() {
        let manifest = zan_manifest::parse(LAKE.as_bytes()).unwrap();
        let of = |toolchain| against_toolchain(&manifest, toolchain);
        assert_eq!(
            of(Some("leanprover/lean4:v4.20.0\n")),
            "the version that this Lake writes"
        );
        assert_eq!(
            of(Some("leanprover/lean4:v4.36.0")),
            "older than the version that this Lake writes"
        );
        assert_eq!(
            of(Some("leanprover/lean4:v4.9.0")),
            "newer than the version that this Lake writes"
        );
        assert_eq!(of(None), "toolchain not in the table, or no lean-toolchain");
    }

    #[test]
    fn options() {
        let args = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
        let options = parse_options(&args(&["corpus", "--as", "7"])).unwrap();
        assert_eq!(options.format, Some(Format::V7));
        assert!(parse_options(&args(&["corpus", "--as", "1.4.0"])).is_err());
        assert!(parse_options(&args(&["corpus", "--expect", "lake"])).is_err());
        assert!(parse_options(&args(&[])).is_err());
    }

    #[test]
    fn finds_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join("c")).unwrap();
        fs::write(root.join("a/b").join(MANIFEST), LAKE).unwrap();
        fs::write(root.join("c").join(MANIFEST), LAKE).unwrap();
        fs::write(root.join("c/lean-toolchain"), "v4.20.0").unwrap();
        assert_eq!(
            manifests(root).unwrap(),
            ["a/b/lake-manifest.json", "c/lake-manifest.json"]
        );
    }
}
