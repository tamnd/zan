//! The question before zan builds a tool that it does not know.
//!
//! The build runs the lakefile of the repository and of its dependencies,
//! and then zan runs the program. So the user must say yes, with an answer
//! to the question or with `--yes`. The yes is for one commit of one
//! repository. zan keeps it as a file in the store:
//!
//! ```text
//! tools-v1/allowed/<owner>+<repository>+<commit>
//! ```
//!
//! So a build that failed, or a build for another toolchain, does not ask
//! again. A tag that moved gives another commit, and zan asks again. A no
//! leaves no record. `zan cache clean` removes the records.

use std::fs;
use std::io::{self, BufRead as _, Write as _};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use zan_errors::{Code, Diagnostic, Exit};
use zan_git::Rev;
use zan_manifest::{Manifest, Source as From};
use zan_store::Store;

use super::ask::Tool;
use super::source::{Exe, cut};
use crate::gc_data::io_error;

/// The records, in the store.
const ALLOWED: &str = "tools-v1/allowed";

/// The owners on GitHub whose packages zan does not name in the question.
const USUAL: [&str; 2] = ["leanprover", "leanprover-community"];

/// The most packages in the question.
const MAX_PACKAGES: usize = 5;

/// The record of one commit.
pub(super) struct Record(PathBuf);

impl Record {
    pub(super) fn of(store: &Store, tool: &Tool, commit: &Rev) -> Self {
        // The yes is for all executables of the commit.
        let mut whole = tool.clone();
        whole.exe = None;
        let name = whole.file_name(commit.as_str());
        Self(store.root().join(ALLOWED).join(name))
    }

    /// The user said yes before. The time of the use is now.
    pub(super) fn is_there(&self) -> bool {
        let there = self.0.is_file();
        if there {
            let _ = fs::File::options()
                .append(true)
                .open(&self.0)
                .and_then(|file| file.set_modified(SystemTime::now()));
        }
        there
    }

    pub(super) fn write(&self, tool: &Tool, commit: &Rev) -> Result<(), Diagnostic> {
        let text = serde_json::json!({"url": tool.url(), "commit": commit.as_str()});
        if let Some(dir) = self.0.parent() {
            fs::create_dir_all(dir).map_err(|e| io_error("create directory", dir, e))?;
        }
        zan_fs::write_atomic(&self.0, text.to_string().as_bytes())
            .map_err(|e| crate::update::fs_error(&e).to_diagnostic())
    }
}

/// Remove the records that nobody used in `keep`.
pub(super) fn sweep(store: &Store, keep: Duration, now: SystemTime) {
    let Ok(entries) = fs::read_dir(store.root().join(ALLOWED)) else {
        return;
    };
    for entry in entries.flatten() {
        let used = entry.metadata().and_then(|meta| meta.modified());
        if used.is_ok_and(|used| now.duration_since(used).is_ok_and(|age| age >= keep)) {
            // The next build asks again, or a later gc removes the file.
            let _ = zan_fs::remove_file(entry.path());
        }
    }
}

/// What the user must know before the answer.
pub(super) struct Question<'a> {
    pub(super) tool: &'a Tool,
    pub(super) version: &'a str,
    pub(super) commit: &'a Rev,
    pub(super) toolchain: &'a str,
    /// The executable, if zan can know it with no run of the lakefile.
    pub(super) exe: Option<&'a Exe>,
    pub(super) manifest: Option<&'a Manifest>,
}

impl Question<'_> {
    fn title(&self) -> String {
        format!(
            "The build of {} and its program run code from this repository on your computer",
            self.tool.name
        )
    }

    fn lines(&self) -> Vec<String> {
        let commit = self.commit.as_str();
        let mut lines = vec![format!("source: {}", self.tool.url())];
        lines.push(if self.version == commit {
            format!("commit: {commit}")
        } else {
            format!("version: {}, commit {commit}", cut(self.version))
        });
        if self.version == commit {
            // GitHub gives the commits of all forks under each URL.
            lines.push(
                "zan cannot tell if this commit is from the repository or from a fork of it"
                    .to_owned(),
            );
        }
        lines.push(match self.exe {
            Some(exe) => format!("program: `{}`", cut(&exe.name)),
            None => "program: only the lakefile tells it, and zan runs the lakefile after your yes"
                .to_owned(),
        });
        lines.push(format!("toolchain: {}", self.toolchain));
        if let Some(manifest) = self.manifest {
            let others = others(manifest);
            if !others.is_empty() {
                let shown = &others[..others.len().min(MAX_PACKAGES)];
                let more = match others.len() - shown.len() {
                    0 => String::new(),
                    more => format!(" and {more} more"),
                };
                lines.push(format!(
                    "packages of other authors, which also run code: {}{more}",
                    shown.join(", ")
                ));
            }
            if crate::gate::has_mathlib(manifest) {
                lines.push(format!("Mathlib: {}", super::mathlib::COST));
            }
        }
        lines
    }

    /// The error when zan cannot ask.
    pub(super) fn refuse(&self) -> Diagnostic {
        let mut error = Diagnostic::new(
            Code::ToolNotAllowed,
            format!("{}, and you did not allow this yet", self.title()),
        );
        for line in self.lines() {
            error = error.detail(line);
        }
        error
            .hint(format!(
                "If you trust this commit, run `{}`. zan asks for each commit one time.",
                self.tool.command_yes(self.commit.as_str())
            ))
            .exit(Exit::Usage)
    }

    /// Ask on the terminal.
    pub(super) fn ask(&self) -> bool {
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "{}:", self.title());
        for line in self.lines() {
            let _ = writeln!(err, "  {line}");
        }
        let _ = write!(err, "Build and run this commit? [y/N] ");
        let _ = err.flush();
        let mut answer = String::new();
        if io::stdin().lock().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES")
    }
}

/// The packages of `manifest` that are not from [`USUAL`], with their
/// URLs. A package in a directory is a part of the repository.
fn others(manifest: &Manifest) -> Vec<String> {
    manifest
        .packages
        .iter()
        .filter_map(|package| match &package.source {
            From::Git { url, .. } if !is_usual(url) => Some(format!(
                "`{}` from {}",
                cut(&package.name.to_string_unescaped()),
                plain_url(url)
            )),
            From::Git { .. } | From::Path { .. } => None,
        })
        .collect()
}

/// `url` with no password, and with an escape for each character that is
/// not ASCII: some letters of other scripts look like the ones of ASCII.
fn plain_url(url: &str) -> String {
    let url = zan_git::redact(url);
    let mut out = String::new();
    for c in cut(&url).chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            out.extend(c.escape_unicode());
        }
    }
    out
}

/// `url` is `https://github.com/OWNER/REPO` with an owner of [`USUAL`].
fn is_usual(url: &str) -> bool {
    let Some((owner, repo)) = url
        .strip_prefix("https://github.com/")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let repo = repo.strip_suffix('/').unwrap_or(repo);
    USUAL.contains(&owner)
        && !repo.is_empty()
        && repo != ".."
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::super::ask::Ask;
    use super::*;

    fn tool(text: &str, exe: Option<&str>) -> Tool {
        let global = zan_cli::parse(["zan", "tool", "run", "x"]).unwrap().global;
        Ask::parse(text, exe, &global).unwrap().tool
    }

    fn manifest(urls: &[&str]) -> Manifest {
        let packages: Vec<serde_json::Value> = urls
            .iter()
            .enumerate()
            .map(|(i, url)| {
                serde_json::json!({
                    "type": "git", "name": format!("p{i}"), "url": url,
                    "rev": "a".repeat(40), "inherited": true, "manifestFile": null,
                    "inputRev": null, "subDir": null, "configFile": "lakefile.toml", "scope": ""
                })
            })
            .collect();
        let json = serde_json::json!({
            "version": "1.1.0", "packagesDir": ".lake/packages", "name": "x",
            "lakeDir": ".lake", "packages": packages
        });
        zan_manifest::parse(json.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn the_packages_of_other_authors() {
        for url in [
            "https://github.com/leanprover/lean4-cli",
            "https://github.com/leanprover-community/batteries.git",
            "https://github.com/leanprover/a/",
        ] {
            assert!(is_usual(url), "{url}");
        }
        for url in [
            "https://github.com/leanprover/../evil/x",
            "https://github.com/leanprover/..",
            "https://github.com/leanprover/",
            "https://github.com/leanprover-evil/x",
            "https://github.com/x/leanprover",
            "https://github.com.evil.org/leanprover/x",
            "https://user@github.com/leanprover/x",
            "https://github.com/leanprover/x?y",
            "http://github.com/leanprover/x",
            "../x",
        ] {
            assert!(!is_usual(url), "{url}");
        }
    }

    #[test]
    fn the_question_has_no_control_characters() {
        let rev = Rev::parse(&"b".repeat(40)).unwrap();
        let tool = tool("a/b", None);
        let mut urls = vec![
            "https://github.com/leanprover/x",
            "https://user:secret@x.org/\u{1b}[2J\u{202e}l\u{435}an",
        ];
        urls.extend(["https://x.org/y"; 6]);
        let manifest = manifest(&urls);
        let exe = Exe {
            name: "\r\u{1b}[1A".into(),
            program: "x".into(),
        };
        let question = Question {
            tool: &tool,
            version: "v4.36.0",
            commit: &rev,
            toolchain: "leanprover/lean4:v4.36.0",
            exe: Some(&exe),
            manifest: Some(&manifest),
        };
        let error = question.refuse();
        let text = error.details().join("\n");
        assert!(
            !text.contains(['\u{1b}', '\r', '\u{202e}', '\u{435}']),
            "{text}"
        );
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("`p0`"), "{text}");
        assert!(
            text.contains("`p5` from https://x.org/y and 2 more"),
            "{text}"
        );
        assert!(!text.contains("Mathlib"), "{text}");
        let commit = rev.as_str();
        assert!(text.contains(&format!("version: v4.36.0, commit {commit}")));
        assert!(error.hints()[0].contains(&format!("`zanx --yes a/b@{commit}`")));
        assert_eq!(error.exit_status(), Exit::Usage);
    }

    #[test]
    fn a_record_is_for_one_commit_of_one_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let rev = |digit: &str| Rev::parse(&digit.repeat(40)).unwrap();
        let record = |text: &str, exe, digit| Record::of(&store, &tool(text, exe), &rev(digit));
        record("a/b", Some("x"), "1")
            .write(&tool("a/b", None), &rev("1"))
            .unwrap();
        assert!(record("A/B@v1", None, "1").is_there());
        assert!(!record("a/b", None, "2").is_there());
        assert!(!record("a/c", None, "1").is_there());

        let hour = Duration::from_secs(3600);
        sweep(&store, hour, SystemTime::now());
        assert!(record("a/b", None, "1").is_there());
        sweep(&store, hour, SystemTime::now() + 2 * hour);
        assert!(!record("a/b", None, "1").is_there());
    }
}
