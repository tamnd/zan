//! `zan-dev lakefile-corpus`: read each `lakefile.toml` of a corpus with
//! `zan-lakefile` (spec 08.2.6).
//!
//! The command finds each file named `lakefile.toml` under a directory. It
//! reads the file with the rules of the Lake of the `lean-toolchain` file
//! next to it, or of `--lake`. It checks that the text that `zan-lakefile`
//! gives back with no edit has the same bytes, and counts the files that
//! Lake rules accept and reject, and the keys that Lake does not read. It
//! also counts the files that a `toml_edit` document writes back with other
//! bytes, and why.
//!
//! With `--expect DIR`, it compares the result with real Lake. For each
//! file, `DIR` has the file of the same path that
//! `lake translate-config toml` wrote from it, or a file `PATH.error` with
//! what Lake wrote when it did not load the file. The command reads the
//! file of Lake with the same rules, and the result must be equal to the
//! result of the original file: Lake writes what it read, so equal
//! results show that zan read the original file as Lake did. When Lake
//! did not load the file, zan must give the same errors at the same
//! positions.
//!
//! ```text
//! zan-dev lakefile-corpus corpus --lake 37 --expect lake-v4.37.0
//! ```
//!
//! With `--edit OUT`, it edits the `[[require]]` entries of each file and
//! writes the edited files under `OUT`. See the `edit` module.
//!
//! With `--lean`, it runs the guarded editor on each `lakefile.lean`. See
//! the `lean` module.
//!
//! The corpus files are data. The command only reads and parses them.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Debug;
use std::fs;
use std::path::{Path, PathBuf};

use zan_lakefile::{Config, LakeVersion, Lakefile, LakefileError};

mod edit;
mod lean;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str =
    "usage: zan-dev lakefile-corpus DIR [--lake MINOR|newest] [--expect DIR | --edit OUT | --lean]";

const LAKEFILE: &str = "lakefile.toml";

#[derive(Debug)]
struct Options {
    dir: PathBuf,
    lake: Option<LakeVersion>,
    expect: Option<PathBuf>,
    edit: Option<PathBuf>,
    lean: bool,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut dir = None;
    let mut lake = None;
    let mut expect = None;
    let mut edit = None;
    let mut lean = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--lake" => lake = Some(lake_of(value()?)?),
            "--expect" => expect = Some(PathBuf::from(value()?)),
            "--edit" => edit = Some(PathBuf::from(value()?)),
            "--lean" => lean = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`\n{USAGE}").into());
            }
            other if dir.is_none() => dir = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument `{other}`\n{USAGE}").into()),
        }
    }
    Ok(Options {
        dir: dir.ok_or(USAGE)?,
        lake,
        expect,
        edit,
        lean,
    })
}

fn lake_of(text: &str) -> Result<LakeVersion> {
    if text == "newest" {
        return Ok(LakeVersion::NEWEST);
    }
    let minor: u32 = text
        .parse()
        .map_err(|_| format!("--lake needs a minor version such as 37, not `{text}`"))?;
    Ok(LakeVersion::new(minor))
}

/// The paths of the files named `file` under a directory, relative to it,
/// with `/` between the parts, in order. Symbolic links are not followed.
fn lakefiles(dir: &Path, file: &str) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, rel)) = stack.pop() {
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let inner = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if kind.is_dir() {
                stack.push((entry.path(), inner));
            } else if kind.is_file() && name == file {
                found.push(inner);
            }
        }
    }
    found.sort();
    Ok(found)
}

#[derive(Debug, Default)]
struct Summary {
    files: usize,
    good: usize,
    causes: BTreeMap<String, usize>,
    unknown: BTreeMap<String, usize>,
    toml_edit: BTreeMap<&'static str, usize>,
}

impl Summary {
    fn add(&mut self, rel: &str, cause: Option<(&str, String)>) {
        self.files += 1;
        match cause {
            None => self.good += 1,
            Some((cause, detail)) => {
                println!("{rel}: {cause}: {detail}");
                *self.causes.entry(cause.to_owned()).or_default() += 1;
            }
        }
    }

    fn print(&self, good: &str) {
        println!("{} files, {} {good}", self.files, self.good);
        for (cause, n) in &self.causes {
            println!("  {n:5}  {cause}");
        }
        if !self.toml_edit.is_empty() {
            println!("files that a toml_edit document writes with other bytes:");
            for (why, n) in &self.toml_edit {
                println!("  {n:5}  {why}");
            }
        }
        if !self.unknown.is_empty() {
            println!("keys that Lake does not read:");
            for (key, n) in &self.unknown {
                println!("  {n:5}  {key}");
            }
        }
    }
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let options = parse_options(args)?;
    if options.lean {
        lean::run(&options, &lakefiles(&options.dir, "lakefile.lean")?);
        return Ok(());
    }
    let files = lakefiles(&options.dir, LAKEFILE)?;
    if let Some(expect) = &options.expect {
        return against_lake(&options, expect, &files);
    }
    if let Some(out) = &options.edit {
        return edit::run(&options, out, &files);
    }
    let mut summary = Summary::default();
    for rel in &files {
        let text = fs::read_to_string(options.dir.join(rel))?;
        if let Some(why) = toml_edit_difference(&text) {
            *summary.toml_edit.entry(why).or_default() += 1;
        }
        let Some(lake) = lake_for(&options, rel) else {
            summary.add(rel, Some(("toolchain before v4.8.0", String::new())));
            continue;
        };
        let cause = match Lakefile::parse(LAKEFILE, &text, lake) {
            Ok(file) => {
                for key in file.unknown_keys() {
                    let table = if key.table.is_empty() { "" } else { key.table };
                    *summary
                        .unknown
                        .entry(format!("[{table}] {}", key.key))
                        .or_default() += 1;
                }
                (file.to_string() != text).then(|| {
                    (
                        "other bytes with no edit",
                        first_difference(&text, &file.to_string()),
                    )
                })
            }
            Err(LakefileError::Syntax { .. }) => Some(("not TOML for zan", String::new())),
            Err(e) => Some(("Lake rules reject it", one_line(&e.to_string()))),
        };
        summary.add(rel, cause);
    }
    summary.print("read, and the same bytes with no edit");
    Ok(())
}

/// Why a `toml_edit` document of the text writes other bytes, if it does.
fn toml_edit_difference(text: &str) -> Option<&'static str> {
    let doc: toml_edit::DocumentMut = text.parse().ok()?;
    let out = doc.to_string();
    if out == text {
        None
    } else if text.contains("\r\n") && out == text.replace("\r\n", "\n") {
        Some("CRLF written as LF")
    } else if !text.ends_with('\n') && out == format!("{text}\n") {
        Some("a newline added at the end")
    } else {
        let mut a: Vec<&str> = text.lines().collect();
        let mut b: Vec<&str> = out.lines().collect();
        a.sort_unstable();
        b.sort_unstable();
        Some(if a == b {
            "lines in other order"
        } else {
            "other changes"
        })
    }
}

/// The Lake release for a file: `--lake`, or else the one of the
/// `lean-toolchain` file next to it, or else the newest.
fn lake_for(options: &Options, rel: &str) -> Option<LakeVersion> {
    if let Some(lake) = options.lake {
        return Some(lake);
    }
    let dir = rel.rfind('/').map_or("", |i| &rel[..=i]);
    let toolchain = format!("{dir}lean-toolchain");
    match fs::read_to_string(options.dir.join(toolchain)) {
        Ok(text) => LakeVersion::of_toolchain(&text),
        Err(_) => Some(LakeVersion::NEWEST),
    }
}

/// Compare with the output of real Lake.
fn against_lake(options: &Options, expect: &Path, files: &[String]) -> Result<()> {
    let lake = options.lake.ok_or("--expect needs --lake")?;
    let mut summary = Summary::default();
    for rel in files {
        let text = fs::read_to_string(options.dir.join(rel))?;
        let lake_text = fs::read_to_string(expect.join(rel)).ok();
        let lake_error = fs::read_to_string(expect.join(format!("{rel}.error"))).ok();
        let zan = Lakefile::parse(LAKEFILE, &text, lake);
        let cause = match (zan, lake_text, lake_error) {
            (Ok(zan), Some(lake_text), _) => same_config(zan.config(), &lake_text, lake),
            (Err(e), None, Some(lake_error)) => same_errors(&e, &lake_error),
            (Ok(_), None, Some(lake_error)) => {
                Some(("Lake rejects it, zan reads it", one_line(&lake_error)))
            }
            (Err(e), Some(_), _) => {
                Some(("zan rejects it, Lake reads it", one_line(&e.to_string())))
            }
            (_, None, None) => Some(("no output of Lake", String::new())),
        };
        summary.add(rel, cause);
    }
    summary.print("read as Lake reads them, or rejected with the errors of Lake");
    Ok(())
}

/// Read the file that Lake wrote and compare what zan reads from it with
/// what zan read from the original file.
fn same_config(zan: &Config, lake_text: &str, lake: LakeVersion) -> Option<(&'static str, String)> {
    let lake_text = without_keywords(lake_text, lake);
    let from_lake = match Lakefile::parse(LAKEFILE, &lake_text, lake) {
        Ok(file) => file,
        Err(e @ LakefileError::Syntax { .. }) => {
            return Some((
                "Lake writes text that is not TOML",
                one_line(&e.to_string()),
            ));
        }
        Err(e) => {
            return Some((
                "zan rejects the file that Lake wrote",
                one_line(&e.to_string()),
            ));
        }
    };
    if let Some(key) = from_lake.unknown_keys().first() {
        return Some(("Lake writes a key that zan does not know", key.to_string()));
    }
    config_difference(zan, from_lake.config(), keywords_lost(lake))
        .map(|d| ("zan reads other values than Lake", d))
}

/// True if `lake translate-config` writes `description` under the key
/// `keywords`, so that both values are lost. Lake v4.12.0 to v4.18.0 do
/// this.
fn keywords_lost(lake: LakeVersion) -> bool {
    matches!(lake.minor(), Some(12..=18))
}

/// The text that Lake wrote, with no `keywords` at the top level if Lake
/// wrote the description there.
fn without_keywords(lake_text: &str, lake: LakeVersion) -> String {
    if !keywords_lost(lake) {
        return lake_text.to_owned();
    }
    let Ok(mut doc) = lake_text.parse::<toml_edit::DocumentMut>() else {
        return lake_text.to_owned();
    };
    doc.remove("keywords");
    doc.to_string()
}

/// The first part of two configurations that is not the same. With
/// `skip_keywords`, `description` and `keywords` are not compared.
fn config_difference(a: &Config, b: &Config, skip_keywords: bool) -> Option<String> {
    fn diff<T: Debug + PartialEq>(what: &str, a: &T, b: &T) -> Option<String> {
        (a != b).then(|| format!("{what}: zan {a:?}, Lake {b:?}"))
    }
    if let Some(d) = diff("name", &a.name, &b.name) {
        return Some(d);
    }
    for ((name, x), (_, y)) in a.package.iter().zip(b.package.iter()) {
        if skip_keywords && (name == "description" || name == "keywords") {
            continue;
        }
        if let Some(d) = diff(name, x, y) {
            return Some(d);
        }
    }
    let names = |c: &Config| {
        c.targets
            .iter()
            .map(|t| (t.kind, t.name.clone()))
            .collect::<Vec<_>>()
    };
    if let Some(d) = diff("targets", &names(a), &names(b)) {
        return Some(d);
    }
    for (x, y) in a.targets.iter().zip(&b.targets) {
        for ((name, u), (_, v)) in x.fields.iter().zip(y.fields.iter()) {
            if let Some(d) = diff(&format!("{} {}", x.name, name), u, v) {
                return Some(d);
            }
        }
    }
    diff("defaultTargets", &a.default_targets, &b.default_targets)
        .or_else(|| diff("require", &a.requires, &b.requires))
        .or_else(|| diff("cache_service", &a.cache_services, &b.cache_services))
}

/// Compare the errors of zan with the errors that Lake wrote. Lake writes
/// `error: FILE:LINE:COLUMN: MESSAGE`; the file name can be another one.
fn same_errors(zan: &LakefileError, lake: &str) -> Option<(&'static str, String)> {
    let lake: Vec<&str> = lake.lines().filter_map(position_and_message).collect();
    match zan {
        LakefileError::Syntax { .. } => None,
        LakefileError::Decode { errors, .. } => {
            let zan: Vec<String> = errors
                .iter()
                .map(|e| format!("{}:{}: {}", e.line, e.column, e.message))
                .collect();
            if zan == lake {
                return None;
            }
            Some((
                "zan gives other errors than Lake",
                format!("zan {zan:?}, Lake {lake:?}"),
            ))
        }
    }
}

/// `LINE:COLUMN: MESSAGE` of a line `error: FILE:LINE:COLUMN: MESSAGE`.
fn position_and_message(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("error: ")?;
    let mut search = rest;
    while let Some(i) = search.find(':') {
        let after = &search[i + 1..];
        let digits = after.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 && after[digits..].starts_with(':') {
            let col = &after[digits + 1..];
            let col_digits = col.chars().take_while(char::is_ascii_digit).count();
            if col_digits > 0 && col[col_digits..].starts_with(": ") {
                return Some(after);
            }
        }
        search = after;
    }
    None
}

fn one_line(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join(" | ")
}

/// The first line that is not the same.
fn first_difference(a: &str, b: &str) -> String {
    for (i, (x, y)) in a.split('\n').zip(b.split('\n')).enumerate() {
        if x != y {
            return format!("line {}: file `{x}` zan `{y}`", i + 1);
        }
    }
    format!("lengths {} and {}", a.len(), b.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lake_error_lines_give_the_position_and_the_message() {
        assert_eq!(
            position_and_message("error: lakefile.toml:2:9: key srcDir: expected string"),
            Some("2:9: key srcDir: expected string")
        );
        assert_eq!(
            position_and_message("error: C:\\a\\lakefile.toml:1:0: missing required key: name"),
            Some("1:0: missing required key: name")
        );
        assert_eq!(
            position_and_message("error: package configuration has errors"),
            None
        );
    }

    #[test]
    fn errors_are_compared_by_position_and_message() {
        let text = "name = \"a\"\nsrcDir = 1\n";
        let zan = Lakefile::parse(LAKEFILE, text, LakeVersion::NEWEST).unwrap_err();
        assert_eq!(
            same_errors(&zan, "error: x/lakefile.toml:2:9: expected string\n"),
            None
        );
        assert!(same_errors(&zan, "error: lakefile.toml:2:8: expected string\n").is_some());
    }

    #[test]
    fn finds_lakefiles() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b").join(LAKEFILE), "name = \"x\"\n").unwrap();
        fs::write(root.join("a/lakefile.lean"), "").unwrap();
        assert_eq!(lakefiles(root, LAKEFILE).unwrap(), ["a/b/lakefile.toml"]);
        let options =
            parse_options(&["x".to_owned(), "--lake".to_owned(), "24".to_owned()]).unwrap();
        assert_eq!(options.lake, Some(LakeVersion::new(24)));
        assert!(parse_options(&[]).is_err());
    }

    #[test]
    fn toml_edit_differences_are_found() {
        assert_eq!(toml_edit_difference("a = 1\n"), None);
        assert_eq!(
            toml_edit_difference("a = 1"),
            Some("a newline added at the end")
        );
        assert_eq!(
            toml_edit_difference("a = 1\r\nb = 2\r\n"),
            Some("CRLF written as LF")
        );
    }
}
