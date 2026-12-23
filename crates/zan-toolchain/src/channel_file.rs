//! The channel `<origin>:lean-toolchain`: the toolchain that a GitHub
//! repository names in the `lean-toolchain` file of its default branch.
//!
//! VS Code runs `lake +leanprover-community/mathlib4:lean-toolchain` to make
//! a Mathlib project. As elan does, zan reads the file at
//! `raw.githubusercontent.com` and then asks the GitHub API. The file can
//! name a channel, also the channel of another repository.
//!
//! The file comes from another computer, so a path or a linked toolchain in
//! it is an error. Only a release can come from it.

use std::ffi::OsString;
use std::fmt;
use std::path::Path;

use zan_errors::{Code, Diagnostic};
use zan_http::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use zan_http::{Client, ErrorKind};
use zan_version::{Channel, Lookup, Remote, ToolchainName};

use crate::Error;

/// The media type for the bytes of a file from the API.
const RAW_JSON: &str = "application/vnd.github.raw+json";
/// A `lean-toolchain` file has one short line.
const LIMIT: u64 = 64 * 1024;
/// The number of files that zan follows. More than a few is a loop.
const MAX_FILES: usize = 8;
/// The number of characters of a bad line in an error.
const SHOWN: usize = 80;

/// The servers of GitHub that send a file of a repository.
#[derive(Clone)]
pub struct GitHub {
    /// The server of the files.
    pub raw: String,
    /// The API.
    pub api: String,
    /// A token for private repositories. zan sends it only to the API.
    pub token: Option<String>,
}

impl GitHub {
    /// GitHub with the token `ZAN_GITHUB_TOKEN` or `GITHUB_TOKEN`.
    /// `lookup` gives the value of a variable.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Self {
        let token = ["ZAN_GITHUB_TOKEN", "GITHUB_TOKEN"]
            .into_iter()
            .filter_map(|name| lookup(name)?.into_string().ok())
            .find(|token| !token.is_empty());
        Self {
            raw: "https://raw.githubusercontent.com".to_owned(),
            api: "https://api.github.com".to_owned(),
            token,
        }
    }
}

impl fmt::Debug for GitHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHub")
            .field("raw", &self.raw)
            .field("api", &self.api)
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

/// Why `<origin>:lean-toolchain` names no toolchain.
#[derive(Debug)]
pub enum ChannelFileError {
    /// The repository or the file does not exist. The value is the origin.
    Missing(String),
    /// The first line is empty, or it is not the name of a release.
    Invalid {
        /// The repository.
        origin: String,
        /// The start of the first line, with no control characters.
        line: String,
    },
    /// The files name each other. The value is the first origin.
    Loop(String),
    /// zan could not download the file.
    Fetch {
        /// The repository.
        origin: String,
        /// The error of the request.
        source: Box<zan_http::Error>,
    },
    /// zan could not make the HTTP client, for example because a mirror is
    /// not valid.
    Client(Box<Diagnostic>),
}

impl ChannelFileError {
    /// The zan error code for this error.
    pub fn code(&self) -> Code {
        match self {
            Self::Missing(_) => Code::UnknownToolchain,
            Self::Invalid { .. } | Self::Loop(_) => Code::ToolchainFileInvalid,
            Self::Fetch { source, .. } => source.code(),
            Self::Client(diagnostic) => diagnostic.code(),
        }
    }

    /// Make a diagnostic with the code, the message, the causes and a hint.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(self.code(), self.to_string());
        match self {
            Self::Missing(_) => diagnostic.hint(
                "Check the name of the repository. For a private repository, set `GITHUB_TOKEN` to a token that can read it",
            ),
            Self::Invalid { .. } | Self::Loop(_) => diagnostic.hint(
                "Use a release or another channel, for example `leanprover/lean4:v4.37.1` or `stable`",
            ),
            Self::Fetch { source, .. } => {
                let of_source = source.to_diagnostic();
                diagnostic = diagnostic.cause_chain(&**source);
                for hint in of_source.hints() {
                    diagnostic = diagnostic.hint(hint);
                }
                diagnostic
            }
            Self::Client(diagnostic) => (**diagnostic).clone(),
        }
    }
}

impl fmt::Display for ChannelFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(origin) => write!(
                f,
                "GitHub has no `lean-toolchain` file on the default branch of `{origin}`"
            ),
            Self::Invalid { origin, line } if line.is_empty() => {
                write!(
                    f,
                    "the `lean-toolchain` file of `{origin}` names no toolchain"
                )
            }
            Self::Invalid { origin, line } => write!(
                f,
                "the `lean-toolchain` file of `{origin}` names `{line}`, which is not a release"
            ),
            Self::Loop(origin) => write!(
                f,
                "the `lean-toolchain` file of `{origin}` leads to more than {MAX_FILES} other files and to no release"
            ),
            Self::Fetch { origin, .. } => {
                write!(f, "zan cannot read the `lean-toolchain` file of `{origin}`")
            }
            Self::Client(diagnostic) => f.write_str(diagnostic.message()),
        }
    }
}

impl std::error::Error for ChannelFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fetch { source, .. } => Some(&**source),
            _ => None,
        }
    }
}

/// The files have no access to this computer, so no name is a directory or
/// a link here.
struct NoLookup;

impl Lookup for NoLookup {
    fn has_lean(&self, _: &Path) -> bool {
        false
    }

    fn is_linked(&self, _: &str) -> bool {
        false
    }
}

/// Replace `<origin>:lean-toolchain` with the name in that file. `read`
/// gives the text of the file for an origin. Other names do not change.
///
/// The result can be `stable`, `beta` or `nightly`. Give it to
/// [`resolve_channel`](crate::resolve_channel) then.
pub fn follow(
    remote: Remote,
    read: &dyn Fn(&str) -> Result<String, Error>,
) -> Result<Remote, Error> {
    let first = remote.origin.clone();
    let mut remote = remote;
    for _ in 0..MAX_FILES {
        if remote.channel != Some(Channel::LeanToolchain) {
            return Ok(remote);
        }
        remote = parse(&remote.origin, &read(&remote.origin)?)?;
    }
    if remote.channel != Some(Channel::LeanToolchain) {
        return Ok(remote);
    }
    Err(Error::ChannelFile(ChannelFileError::Loop(first)))
}

/// The name on the first line of the file of `origin`.
fn parse(origin: &str, text: &str) -> Result<Remote, Error> {
    let line = text.lines().next().unwrap_or("").trim();
    match zan_version::parse_name(line, Path::new("/"), &NoLookup) {
        Ok(ToolchainName::Remote(remote)) => Ok(remote),
        _ => Err(Error::ChannelFile(ChannelFileError::Invalid {
            origin: origin.to_owned(),
            line: line
                .chars()
                .filter(|c| !c.is_control())
                .take(SHOWN)
                .collect(),
        })),
    }
}

/// Download the `lean-toolchain` file on the default branch of `origin`.
///
/// zan asks the API only if the first server does not send the file. The
/// API gets the token, so that zan can read a private repository. With a
/// mirror of the first server, zan asks only the mirror.
pub fn channel_file(client: &Client, origin: &str, github: &GitHub) -> Result<String, Error> {
    let raw = client
        .get(&format!("{}/{origin}/HEAD/lean-toolchain", github.raw))
        .limit(LIMIT)
        .bytes();
    let first = match raw {
        Ok(bytes) => return Ok(text(&bytes)),
        Err(e) => e,
    };
    let failed = |source| {
        Err(Error::ChannelFile(ChannelFileError::Fetch {
            origin: origin.to_owned(),
            source: Box::new(source),
        }))
    };
    if matches!(first.kind(), ErrorKind::Offline) || first.mirror_of().is_some() {
        return failed(first);
    }
    let mut request = client
        .get(&format!(
            "{}/repos/{origin}/contents/lean-toolchain",
            github.api
        ))
        .header(ACCEPT, HeaderValue::from_static(RAW_JSON))
        .limit(LIMIT);
    if let Some(token) = &github.token
        && let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {token}"))
    {
        value.set_sensitive(true);
        request = request.header(AUTHORIZATION, value);
    }
    let missing = |e: &zan_http::Error| matches!(e.kind(), ErrorKind::NotFound(_));
    match request.bytes() {
        Ok(bytes) => Ok(text(&bytes)),
        // The token is not valid. Without this error, the user sees only
        // that there is no file.
        Err(second) if github.token.is_some() && matches!(second.kind(), ErrorKind::Auth(_)) => {
            failed(second)
        }
        Err(second) if missing(&first) || missing(&second) => Err(Error::ChannelFile(
            ChannelFileError::Missing(origin.to_owned()),
        )),
        Err(_) => failed(first),
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_errors::Code;

    /// Follow `me/a:lean-toolchain`, where `files` are the files of the
    /// repositories.
    fn run(files: &[(&str, &str)]) -> Result<String, Error> {
        let read = |origin: &str| {
            files
                .iter()
                .find(|(name, _)| *name == origin)
                .map(|(_, text)| (*text).to_owned())
                .ok_or_else(|| Error::ChannelFile(ChannelFileError::Missing(origin.to_owned())))
        };
        let start = parse("test", "me/a:lean-toolchain")?;
        follow(start, &read).map(|remote| remote.to_string())
    }

    #[test]
    fn the_first_line_names_the_toolchain() {
        for (text, name) in [
            ("leanprover/lean4:v4.37.1\n", "leanprover/lean4:v4.37.1"),
            ("  v4.37.1 \r\nmore text\n", "leanprover/lean4:v4.37.1"),
            ("stable", "leanprover/lean4:stable"),
            ("other/fork:v4.40.0", "other/fork:v4.40.0"),
        ] {
            assert_eq!(run(&[("me/a", text)]).unwrap(), name, "{text:?}");
        }
    }

    #[test]
    fn a_file_can_name_the_file_of_another_repository() {
        let files = [("me/a", "me/b:lean-toolchain\n"), ("me/b", "v4.36.0\n")];
        assert_eq!(run(&files).unwrap(), "leanprover/lean4:v4.36.0");
        let e = run(&files[..1]).unwrap_err();
        assert!(
            matches!(&e, Error::ChannelFile(ChannelFileError::Missing(origin)) if origin == "me/b")
        );
        assert_eq!(e.code(), Code::UnknownToolchain);
    }

    #[test]
    fn a_loop_is_an_error() {
        let files = [
            ("me/a", "me/b:lean-toolchain"),
            ("me/b", "me/a:lean-toolchain"),
        ];
        let e = run(&files).unwrap_err();
        assert!(
            matches!(&e, Error::ChannelFile(ChannelFileError::Loop(origin)) if origin == "me/a")
        );
        assert_eq!(e.code(), Code::ToolchainFileInvalid);
    }

    #[test]
    fn bad_text_is_an_error() {
        let long = "<".repeat(5000);
        for text in [
            "",
            "\nv4.37.1\n",
            "<!DOCTYPE html>",
            "bad name",
            "../toolchain",
            "/tmp/toolchain",
            "\u{1b}[31mred",
            // These would leave the directory of the repository in the URL.
            "me/..:lean-toolchain",
            "../me:lean-toolchain",
            "me/b/../c:lean-toolchain",
            "me/b?c:lean-toolchain",
            "me/b#c:lean-toolchain",
            "me/%2e%2e:lean-toolchain",
            &long,
        ] {
            let e = run(&[("me/a", text)]).unwrap_err();
            assert!(
                matches!(e, Error::ChannelFile(ChannelFileError::Invalid { .. })),
                "{text:?}"
            );
            assert_eq!(e.code(), Code::ToolchainFileInvalid);
            let message = e.to_string();
            assert!(message.contains("`me/a`"), "{message}");
            assert!(message.len() < 300, "{message}");
            assert!(!message.contains('\u{1b}'), "{message}");
        }
    }
}
