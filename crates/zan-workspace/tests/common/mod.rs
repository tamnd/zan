//! Helpers for the tests: files on the disk, manifests, and a lakefile
//! reader that reads a small test format.

#![allow(dead_code, unreachable_pub)]

use std::fs;
use std::path::{Path, PathBuf};

use zan_imports::Name;
use zan_resolver::{InputVer, Require, RequireSource};
use zan_workspace::{ConfigAt, ConfigReader, PackageConfig, ReadError, canonical};

/// Write `text` to `dir/rel`, with the parent directories.
pub fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A temporary directory and its canonical path.
pub fn temp() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = canonical(tmp.path()).unwrap();
    (tmp, dir)
}

/// A manifest with these package entries, in JSON.
pub fn manifest(packages_dir: &str, entries: &[String]) -> String {
    format!(
        r#"{{"version": "1.1.0", "packagesDir": "{packages_dir}", "packages": [{}], "name": "ws", "lakeDir": ".lake"}}"#,
        entries.join(", ")
    )
}

/// A Git entry of a manifest.
pub fn git_entry(name: &str, sub_dir: Option<&str>, config_file: &str) -> String {
    let sub_dir = sub_dir.map_or("null".to_owned(), |s| format!("\"{s}\""));
    format!(
        r#"{{"url": "https://example.com/{name}", "type": "git", "subDir": {sub_dir}, "scope": "", "rev": "0123456789abcdef0123456789abcdef01234567", "name": "{name}", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false, "configFile": "{config_file}"}}"#
    )
}

/// A path entry of a manifest.
pub fn path_entry(name: &str, dir: &str, config_file: &str) -> String {
    format!(
        r#"{{"type": "path", "scope": "", "name": "{name}", "manifestFile": "lake-manifest.json", "inherited": false, "dir": "{dir}", "configFile": "{config_file}"}}"#
    )
}

/// A reader of a test format, one line for each field:
///
/// ```text
/// name = NAME
/// packagesDir = DIR
/// require NAME git URL
/// require NAME path DIR
/// require NAME scope SCOPE
/// require NAME
/// fail
/// ```
#[derive(Debug, Default)]
pub struct TestReader {
    /// The lakefiles read, as `rel_dir/file`.
    pub read: Vec<String>,
}

impl ConfigReader for TestReader {
    fn read(&mut self, at: &ConfigAt<'_>) -> Result<PackageConfig, ReadError> {
        self.read.push(format!("{}/{}", at.rel_dir, at.file));
        let text = fs::read_to_string(at.path()).unwrap();
        let mut config = PackageConfig::new(Name::anonymous());
        for line in text.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            match words.as_slice() {
                ["name", "=", name] => config.name = Name::parse(name),
                ["packagesDir", "=", dir] => config.packages_dir = Some((*dir).to_owned()),
                ["fail"] => {
                    return Err(ReadError::Invalid {
                        message: "test failure".to_owned(),
                    });
                }
                ["require", name, rest @ ..] => {
                    let (scope, source) = match rest {
                        ["git", url] => (
                            String::new(),
                            Some(RequireSource::Git {
                                url: (*url).to_owned(),
                                rev: None,
                                sub_dir: None,
                            }),
                        ),
                        ["path", dir] => (
                            String::new(),
                            Some(RequireSource::Path {
                                dir: (*dir).to_owned(),
                                copy: false,
                            }),
                        ),
                        ["scope", scope] => ((*scope).to_owned(), None),
                        [] => (String::new(), None),
                        _ => panic!("bad test line {line}"),
                    };
                    config.requires.push(Require {
                        name: Name::parse(name),
                        scope,
                        version: InputVer::None,
                        source,
                    });
                }
                [] => {}
                _ => panic!("bad test line {line}"),
            }
        }
        Ok(config)
    }
}
