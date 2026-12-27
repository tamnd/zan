//! What the user asks for: a tool, its version and its executable.

use std::fmt::Write as _;

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic, Exit};
use zan_git::Rev;

use crate::gate::quote;

/// A tool that zan knows by a short name.
#[derive(Debug)]
pub(super) struct Known {
    /// The name for the command line.
    name: &'static str,
    /// The owner and the name of the repository on GitHub.
    repo: (&'static str, &'static str),
    /// The executable target of Lake, which is also the name of the
    /// program.
    pub(super) exe: &'static str,
}

/// The tools that zan knows. Each repository must have a tag with the name
/// of each Lean release that it supports. zan builds and runs them with no
/// question.
const KNOWN: &[Known] = &[Known {
    name: "repl",
    repo: ("leanprover-community", "repl"),
    exe: "repl",
}];

/// The longest version that a directory name can have, after
/// [`encode`].
pub(super) const MAX_VERSION: usize = 100;

/// The longest directory name of a tool. zan adds up to 60 characters for
/// a build, and a file system allows 255.
const MAX_DIR: usize = 120;

/// The longest names of an owner and of a repository on GitHub.
const MAX_OWNER: usize = 39;
const MAX_REPO: usize = 100;

/// A tool and the options that the user gave for it.
#[derive(Debug, Clone)]
pub(super) struct Tool {
    /// The name as the user wrote it: `repl` or `OWNER/REPO`.
    pub(super) name: String,
    pub(super) owner: String,
    pub(super) repo: String,
    /// The tool is in [`KNOWN`].
    pub(super) known: Option<&'static Known>,
    /// The name after `--exe`, if it is not the one of a known tool.
    pub(super) exe: Option<String>,
    /// The toolchain of the command line, for the commands in the hints.
    toolchain: Option<String>,
}

/// What the user asks for.
#[derive(Debug)]
pub(super) struct Ask {
    pub(super) tool: Tool,
    /// The text after `@`.
    pub(super) version: Option<String>,
}

impl Ask {
    /// Read `NAME[@VERSION]` or `OWNER/REPO[@VERSION]`.
    pub(super) fn parse(
        text: &str,
        exe: Option<&str>,
        global: &GlobalArgs,
    ) -> Result<Self, Diagnostic> {
        let (name, version) = match text.split_once('@') {
            Some((name, version)) => (name, Some(version)),
            None => (text, None),
        };
        let Some(mut tool) = Tool::find(name) else {
            return Err(unknown(name));
        };
        tool.toolchain.clone_from(&global.toolchain);
        tool.exe = exe
            .filter(|exe| tool.known.is_none_or(|known| known.exe != *exe))
            .map(str::to_owned);
        // An upper case commit is the same commit.
        let version = version.map(|v| Rev::parse(v).map_or(v.to_owned(), |r| r.as_str().into()));
        if let Some(version) = &version
            && (version.is_empty()
                || version.starts_with('-')
                || version.contains(|c: char| c.is_whitespace() || c.is_control())
                || encode(version).len() > MAX_VERSION)
        {
            return Err(Diagnostic::new(
                Code::VersionNotFound,
                format!("`{}` is not a version of a tool", printable(version)),
            )
            .detail("a version is a tag or a full commit")
            .hint(format!(
                "Run `{}`. zan then takes the version of the toolchain.",
                tool.command(None)
            ))
            .exit(Exit::Usage));
        }
        Ok(Self { tool, version })
    }
}

/// The error for a name that is no tool.
fn unknown(name: &str) -> Diagnostic {
    let names: Vec<String> = KNOWN.iter().map(|t| format!("`{}`", t.name)).collect();
    let error = Diagnostic::new(
        Code::UnknownTarget,
        format!("zan does not know the tool `{}`", printable(name)),
    )
    .detail(format!("zan knows {}", names.join(", ")))
    .detail("each other tool needs its repository on GitHub, as OWNER/REPO");
    // A URL of GitHub has the owner and the repository in it.
    let short = name
        .trim_start_matches("https://")
        .trim_start_matches("github.com/")
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let tool = Tool::find(short).filter(|tool| tool.known.is_none());
    error
        .hint(match tool {
            Some(tool) => format!("Run `{}`", tool.command(None)),
            None => format!("Run `zanx {}`", KNOWN[0].name),
        })
        .exit(Exit::Usage)
}

impl Tool {
    /// The tool with this name.
    fn find(name: &str) -> Option<Self> {
        let known = KNOWN.iter().find(|tool| tool.name == name);
        let (owner, repo) = match known {
            Some(known) => known.repo,
            None => name.split_once('/').filter(|(o, r)| is_repo(o, r))?,
        };
        let same = |known: &&Known| {
            known.repo.0.eq_ignore_ascii_case(owner) && known.repo.1.eq_ignore_ascii_case(repo)
        };
        Some(Self {
            name: name.to_owned(),
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            known: KNOWN.iter().find(same),
            exe: None,
            toolchain: None,
        })
    }

    pub(super) fn url(&self) -> String {
        format!("https://github.com/{}/{}", self.owner, self.repo)
    }

    /// The program of a known tool. zan does not have to read the source
    /// for it.
    pub(super) fn usual(&self) -> Option<&'static str> {
        let known = self.known?;
        self.exe.is_none().then_some(known.exe)
    }

    /// A file name for this repository, the version or commit `version`,
    /// and `--exe`. GitHub ignores the case of a repository. `+` cannot be
    /// in a part, so two tools never get the same name.
    pub(super) fn file_name(&self, version: &str) -> String {
        let mut name = format!(
            "{}+{}+{}",
            encode(&self.owner.to_ascii_lowercase()),
            encode(&self.repo.to_ascii_lowercase()),
            encode(version)
        );
        if let Some(exe) = &self.exe {
            let _ = write!(name, "+{}", encode(exe));
        }
        // Windows removes a dot at the end.
        if name.len() > MAX_DIR || name.ends_with('.') {
            let hash = blake3::hash(name.as_bytes()).to_hex();
            // The name is ASCII.
            name.truncate(MAX_DIR - 33);
            let _ = write!(name, "+{}", &hash[..32]);
        }
        name
    }

    /// The command that runs this tool with this version.
    pub(super) fn command(&self, version: Option<&str>) -> String {
        self.command_with(self.toolchain.as_deref(), &[], version)
    }

    /// The command for the executable `exe`.
    pub(super) fn command_for(&self, exe: &str, version: Option<&str>) -> String {
        let other = Self {
            exe: Some(exe.to_owned()),
            ..self.clone()
        };
        other.command(version)
    }

    /// The command that answers yes for this commit.
    pub(super) fn command_yes(&self, commit: &str) -> String {
        self.command_with(self.toolchain.as_deref(), &["--yes"], Some(commit))
    }

    /// The command with another toolchain.
    pub(super) fn command_on(&self, toolchain: &str, version: Option<&str>) -> String {
        self.command_with(Some(toolchain), &[], version)
    }

    fn command_with(
        &self,
        toolchain: Option<&str>,
        options: &[&str],
        version: Option<&str>,
    ) -> String {
        let mut words = vec!["zanx".to_owned()];
        words.extend(toolchain.map(|name| quote(&format!("+{name}"))));
        words.extend(options.iter().map(|&option| option.to_owned()));
        if let Some(exe) = &self.exe {
            words.push(if exe.starts_with('-') {
                quote(&format!("--exe={exe}"))
            } else {
                format!("--exe {}", quote(exe))
            });
        }
        words.push(match version {
            Some(version) => quote(&format!("{}@{version}", self.name)),
            None => self.name.clone(),
        });
        words.join(" ")
    }
}

/// `owner/repo` can be a repository on GitHub.
fn is_repo(owner: &str, repo: &str) -> bool {
    let word = |text: &str, max: usize, more: &[u8]| {
        (1..=max).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || more.contains(&b))
    };
    word(owner, MAX_OWNER, b"_-")
        && !owner.starts_with('-')
        && word(repo, MAX_REPO, b"._-")
        && repo != "."
        && repo != ".."
        // A URL can end so, but a name cannot.
        && !repo.to_ascii_lowercase().ends_with(".git")
}

/// `text` with an escape for each character that a terminal does not show
/// as it is: control characters, and those that hide or turn text.
pub(super) fn printable(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\'' | '"' => out.push(c),
            _ => out.extend(c.escape_debug()),
        }
    }
    out
}

/// `text` as a part of a file name. Two texts that differ only in case get
/// two names on each system.
pub(super) fn encode(text: &str) -> String {
    let mut name = String::new();
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => name.push(char::from(byte)),
            _ => {
                let _ = write!(name, "%{byte:02x}");
            }
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global(args: &[&str]) -> GlobalArgs {
        let args = [&["zan"], args, &["tool", "run", "x"]].concat();
        zan_cli::parse(args).unwrap().global
    }

    fn parse(text: &str, exe: Option<&str>) -> Result<Ask, Diagnostic> {
        Ask::parse(text, exe, &global(&[]))
    }

    #[test]
    fn a_tool_with_and_without_a_version() {
        let ask = parse("repl", None).unwrap();
        assert_eq!((ask.tool.usual(), ask.version), (Some("repl"), None));
        let ask = parse("repl@v4.37.0", None).unwrap();
        assert_eq!(ask.version.as_deref(), Some("v4.37.0"));
        let ask = parse(&format!("a/b@{}", "AB".repeat(20)), None).unwrap();
        assert_eq!(ask.version, Some("ab".repeat(20)));
        for bad in [
            "repl@",
            "repl@-x",
            "a/b@a b",
            "a/b@a\nb",
            &format!("repl@{}", "a".repeat(101)),
        ] {
            let error = parse(bad, None).unwrap_err();
            assert_eq!(error.code(), Code::VersionNotFound, "{bad}");
        }
        assert!(parse("a/b@", None).unwrap_err().hints()[0].contains("`zanx a/b`"));
    }

    #[test]
    fn a_name_that_is_no_tool() {
        for name in [
            "", "Repl", "--help", "@v1", "a/b/c", "a/", "/b", "-a/b", "a/..", "a/.", "a b/c",
            "a/b\n", "a.b/c", "é/b",
        ] {
            let error = parse(name, None).unwrap_err();
            assert_eq!(error.code(), Code::UnknownTarget, "{name}");
            assert_eq!(error.hints(), ["Run `zanx repl`"], "{name}");
        }
        for url in [
            "https://github.com/a/b",
            "github.com/a/b.git",
            "a/b.git",
            "a/b/",
        ] {
            let error = parse(url, None).unwrap_err();
            assert_eq!(error.hints(), ["Run `zanx a/b`"], "{url}");
        }
    }

    #[test]
    fn a_known_repository_is_the_known_tool() {
        let long = parse("LeanProver-Community/REPL", Some("repl"))
            .unwrap()
            .tool;
        let short = parse("repl", None).unwrap().tool;
        assert_eq!(long.usual(), Some("repl"));
        assert_eq!(long.file_name("v1"), short.file_name("v1"));
        assert_eq!(short.file_name("v1"), "leanprover-community+repl+v1");
        let other = parse("repl", Some("test")).unwrap().tool;
        assert_eq!(other.usual(), None);
        assert_eq!(other.file_name("v1"), "leanprover-community+repl+v1+test");
    }

    #[test]
    fn names_differ_on_a_system_that_ignores_case() {
        assert_eq!(encode("v4.37.0-rc1"), "v4.37.0-rc1");
        assert_eq!(encode("V1/x%2f+"), "%561%2fx%252f%2b");
        let name = |tool: &str, exe: Option<&str>| parse(tool, exe).unwrap().tool.file_name("v1");
        assert_eq!(name("A/b", None), name("a/B", None));
        assert_ne!(name("a/b", Some("X")), name("a/b", Some("x")));
        assert_ne!(name("a/b", None), name("a/b", Some("b")));
        let long = "x".repeat(200);
        assert_eq!(name("a/b", Some(&long)).len(), MAX_DIR);
        assert_ne!(
            name("a/b", Some(&long)),
            name("a/b", Some(&format!("{long}y")))
        );
        assert!(!name("a/b", Some("x.")).ends_with('.'));
    }

    #[test]
    fn commands_for_the_hints() {
        let tool = Ask::parse("a/b", Some("x y"), &global(&["--toolchain", "v4.36.0"]))
            .unwrap()
            .tool;
        assert_eq!(tool.command(None), "zanx +v4.36.0 --exe 'x y' a/b");
        assert_eq!(
            tool.command_yes("12"),
            "zanx +v4.36.0 --yes --exe 'x y' a/b@12"
        );
        assert_eq!(
            tool.command_on("v4.1.0", Some("$x")),
            "zanx +v4.1.0 --exe 'x y' 'a/b@$x'"
        );
        let tool = parse("a/b", None).unwrap().tool;
        assert_eq!(tool.command(Some("v1")), "zanx a/b@v1");
        assert_eq!(tool.command_for("-x", None), "zanx --exe=-x a/b");
    }

    #[test]
    fn text_of_a_stranger() {
        assert_eq!(printable("it's \"a\" «b» é"), "it's \"a\" «b» é");
        assert_eq!(
            printable("a\u{1b}[2J\u{202e}\u{200b}\r\n\\"),
            "a\\u{1b}[2J\\u{202e}\\u{200b}\\r\\n\\\\"
        );
    }
}
