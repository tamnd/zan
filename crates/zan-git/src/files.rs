//! Check the files of a clone against a commit, with the hash of each
//! file.
//!
//! `git status` trusts the size and the times of a file that it saw
//! before. This check does not: git reads and hashes each tracked file
//! again. It changes nothing in the clone. The index that it needs is a
//! new file in the temporary directory, which zan removes after.

use std::path::Path;
use std::process::Output;

use crate::clone::failed;
use crate::error::Error;
use crate::git::Git;
use crate::rev::Rev;

/// What [`Git::clone_files`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Files {
    /// The tracked files whose content or mode is not as in the commit,
    /// and the tracked files that are gone. Each path is relative to the
    /// clone, with `/`.
    pub changed: Vec<String>,
    /// The files that git does not track and does not ignore, outside the
    /// `.lake` directory of the package. Lake makes some of them.
    pub untracked: Vec<String>,
    /// The filter drivers that the git config defines, by name. zan runs
    /// none of them, so a file that `.gitattributes` gives to one of them
    /// can show as changed.
    pub filters: Vec<String>,
}

impl Git {
    /// Hash each file of the clone in `dir` and compare it with the commit
    /// `rev`. The checkout rules of git still hold: with `eol=crlf` or
    /// `core.autocrlf`, a file with CRLF line ends is as in the commit.
    ///
    /// No hook and no filter driver runs, and git writes nothing in the
    /// clone.
    ///
    /// # Errors
    ///
    /// git cannot start, or it cannot read the clone or the commit.
    pub fn clone_files(&self, dir: &Path, rev: &Rev) -> Result<Files, Error> {
        let index = std::env::temp_dir().join(format!("zan-index-{}", crate::repo::unique()));
        let result = self.files_with(dir, rev, &index);
        let _ = std::fs::remove_file(&index);
        result
    }

    fn files_with(&self, dir: &Path, rev: &Rev, index: &Path) -> Result<Files, Error> {
        let filters = self.filter_names(dir)?;
        // `in_clone` turns off `core.fsmonitor`, which can name a command.
        let mut config = vec![
            "core.hooksPath=/dev/null".to_owned(),
            "core.splitIndex=false".to_owned(),
            "core.untrackedCache=false".to_owned(),
        ];
        for name in &filters {
            // An empty command is no filter, and a filter that is not
            // required may be absent.
            for key in ["clean", "smudge", "process"] {
                config.push(format!("filter.{name}.{key}="));
            }
            config.push(format!("filter.{name}.required=false"));
        }
        let run = |op: &'static str, args: &[&str]| -> Result<Output, Error> {
            let mut all: Vec<&str> = Vec::with_capacity(config.len() * 2 + args.len());
            for item in &config {
                all.extend(["-c", item.as_str()]);
            }
            all.extend_from_slice(args);
            let output = self.in_clone_with_index(dir, index, &all)?;
            if output.status.success() {
                Ok(output)
            } else {
                Err(failed(op, &output))
            }
        };
        run("read-tree", &["read-tree", rev.as_str()])?;
        // The new index has no stat data, so `--refresh` hashes each file.
        // `-q` lets it go on past a file that differs.
        run("update-index", &["update-index", "-q", "--refresh"])?;
        let changed = run(
            "diff-files",
            &["diff-files", "--name-only", "-z", "--ignore-submodules"],
        )?;
        let untracked = run(
            "ls-files",
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                ".",
                ":(exclude).lake",
            ],
        )?;
        Ok(Files {
            changed: paths(&changed.stdout),
            untracked: paths(&untracked.stdout),
            filters,
        })
    }

    /// The names of the filter drivers in the git config of the clone, in
    /// all its scopes.
    fn filter_names(&self, dir: &Path) -> Result<Vec<String>, Error> {
        let output = self.in_clone(dir, &["config", "-z", "--get-regexp", r"^filter\."])?;
        // `git config --get-regexp` exits with 1 when no key matches.
        match output.status.code() {
            Some(0) => {}
            Some(1) => return Ok(Vec::new()),
            _ => return Err(failed("config", &output)),
        }
        let mut names: Vec<String> = output
            .stdout
            .split(|b| *b == 0)
            .filter_map(|item| {
                // Each item is `key\nvalue`, and the key is
                // `filter.<name>.<variable>`.
                let key = item.split(|b| *b == b'\n').next()?;
                let key = String::from_utf8_lossy(key);
                let rest = key.strip_prefix("filter.")?;
                let (name, _) = rest.rsplit_once('.')?;
                Some(name.to_owned())
            })
            .collect();
        names.sort();
        names.dedup();
        // `-c` ends the key at the first `=`, so zan could not turn such a
        // filter off.
        if let Some(name) = names.iter().find(|name| name.contains('=')) {
            return Err(Error::Git {
                op: "config",
                url: None,
                status: None,
                stderr: format!(
                    "zan cannot turn off the filter `{name}`, because its name has `=`"
                ),
            });
        }
        Ok(names)
    }
}

/// The paths of NUL-separated git output.
fn paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect()
}
