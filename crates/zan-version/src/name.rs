//! The elan toolchain name grammar.
//!
//! zan accepts the same names as elan and makes them canonical in the same
//! way. The grammar is elan's regular expression:
//!
//! ```text
//! ^(?:([a-zA-Z0-9-_]+[/][a-zA-Z0-9-_]+)[:])?([a-zA-Z0-9-.]+)$
//! ```
//!
//! This module matches it by hand, so that zan does not need a regex engine.

use std::fmt;
use std::path::{Path, PathBuf};

/// The default origin for a name with no origin.
pub const DEFAULT_ORIGIN: &str = "leanprover/lean4";

/// A channel. zan replaces a channel with a real release when it resolves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Channel {
    /// The newest stable release.
    Stable,
    /// The newest release candidate.
    Beta,
    /// The newest nightly build.
    Nightly,
    /// The toolchain in the `lean-toolchain` file of the origin repository.
    LeanToolchain,
}

impl Channel {
    /// Parse a channel name.
    pub fn parse(s: &str) -> Option<Channel> {
        match s {
            "stable" => Some(Channel::Stable),
            "beta" => Some(Channel::Beta),
            "nightly" => Some(Channel::Nightly),
            "lean-toolchain" => Some(Channel::LeanToolchain),
            _ => None,
        }
    }

    /// The channel name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Beta => "beta",
            Channel::Nightly => "nightly",
            Channel::LeanToolchain => "lean-toolchain",
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A toolchain name after parsing, before channels are resolved.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolchainName {
    /// A toolchain that a user linked with `elan toolchain link` or
    /// `zan toolchain link`.
    Local(String),
    /// A release that zan can download.
    Remote(Remote),
    /// A directory that contains `bin/lean`.
    Path(PathBuf),
}

/// A release that zan can download, such as `leanprover/lean4:v4.37.1`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Remote {
    /// The GitHub repository, such as `leanprover/lean4`.
    pub origin: String,
    /// The release tag, such as `v4.37.1`, or a channel name.
    pub release: String,
    /// The channel, if the release is a channel name.
    pub channel: Option<Channel>,
}

impl Remote {
    /// The directory name that elan and zan use for this toolchain.
    ///
    /// `/` changes to `--`, then `:` changes to `---`. For example,
    /// `leanprover/lean4:v4.37.1` gives `leanprover--lean4---v4.37.1`.
    pub fn dir_name(&self) -> String {
        dir_name(&self.to_string())
    }
}

impl fmt::Display for Remote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.origin, self.release)
    }
}

impl fmt::Display for ToolchainName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolchainName::Local(name) => f.write_str(name),
            ToolchainName::Remote(remote) => remote.fmt(f),
            ToolchainName::Path(path) => path.display().fmt(f),
        }
    }
}

/// Encode a canonical toolchain name as a directory name, as elan does.
pub fn dir_name(canonical: &str) -> String {
    canonical.replace('/', "--").replace(':', "---")
}

/// Decode a directory name from `~/.elan/toolchains`, as elan does.
///
/// elan calls this a best effort: an origin that contains `--` does not
/// decode correctly. zan uses it only for elan's directories.
pub fn from_dir_name(dir: &str) -> String {
    dir.replace("---", ":").replace("--", "/")
}

/// The facts about the file system that the parser needs.
///
/// The parser itself does no I/O, so that tests can give any answers.
pub trait Lookup {
    /// True if `dir/bin/lean` (or `lean.exe` on Windows) is a file.
    fn has_lean(&self, dir: &Path) -> bool;
    /// True if a linked toolchain with this name exists.
    fn is_linked(&self, name: &str) -> bool;
}

/// Why a toolchain name is not valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameError {
    /// The name is empty.
    Empty,
    /// The name does not match the grammar.
    Invalid(String),
    /// The name is a path, but the directory has no `bin/lean`.
    NoLean(PathBuf),
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NameError::Empty => f.write_str("the toolchain name is empty"),
            NameError::Invalid(name) => write!(f, "`{name}` is not a valid toolchain name"),
            NameError::NoLean(path) => write!(
                f,
                "no Lean toolchain found at `{}`: expected `{}` to exist",
                path.display(),
                path.join("bin").join("lean").display()
            ),
        }
    }
}

impl std::error::Error for NameError {}

fn is_origin_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn is_release_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'.'
}

fn is_origin(s: &str) -> bool {
    match s.split_once('/') {
        Some((owner, repo)) => {
            !owner.is_empty()
                && !repo.is_empty()
                && owner.bytes().all(is_origin_char)
                && repo.bytes().all(is_origin_char)
        }
        None => false,
    }
}

fn is_release(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(is_release_char)
}

/// Match elan's regular expression. Return the origin, if any, and the release.
pub fn match_grammar(name: &str) -> Option<(Option<&str>, &str)> {
    match name.split_once(':') {
        Some((origin, release)) => {
            (is_origin(origin) && is_release(release)).then_some((Some(origin), release))
        }
        None => is_release(name).then_some((None, name)),
    }
}

/// True if a name is clearly a path: absolute, or it starts with `./`,
/// `../`, `.\` or `..\`.
pub fn looks_like_path(name: &str) -> bool {
    Path::new(name).is_absolute()
        || name.starts_with('/')
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|p| name.starts_with(p))
}

/// Parse a toolchain name, as elan's `lookup_unresolved_toolchain_desc` does.
///
/// `base_dir` is the directory of the `lean-toolchain` file, or the current
/// directory for a name from the command line. The caller trims the name.
pub fn parse_name(
    name: &str,
    base_dir: &Path,
    lookup: &impl Lookup,
) -> Result<ToolchainName, NameError> {
    // 1. A directory with `bin/lean` is a path toolchain. As in elan, this
    // check comes first, so an empty name names `base_dir` itself.
    let path = if Path::new(name).is_absolute() {
        PathBuf::from(name)
    } else {
        base_dir.join(name)
    };
    if lookup.has_lean(&path) {
        return Ok(ToolchainName::Path(path));
    }
    // As in elan 4.5, a name that is clearly a path must have `bin/lean`.
    // On Windows `/x` is not absolute, so it falls through to step 2.
    if looks_like_path(name) && (Path::new(name).is_absolute() || !name.starts_with('/')) {
        return Err(NameError::NoLean(path));
    }

    if name.is_empty() {
        return Err(NameError::Empty);
    }

    // 2. On Windows, a name that starts with `/` is a path toolchain, as in
    // elan's `from_resolved_str`. zan reports a missing `bin/lean` when it
    // uses the toolchain.
    if name.starts_with('/') {
        return Ok(ToolchainName::Path(PathBuf::from(name)));
    }

    // 3. The grammar.
    let Some((origin, release)) = match_grammar(name) else {
        return Err(NameError::Invalid(name.to_owned()));
    };

    // 4. A linked toolchain. As in elan, the release names it even if the
    // name has an origin: `a/b:my-build` is the linked toolchain `my-build`.
    if lookup.is_linked(release) {
        return Ok(ToolchainName::Local(release.to_owned()));
    }

    // 5 to 8. Defaults and normal forms.
    let mut origin = origin.unwrap_or(DEFAULT_ORIGIN).to_owned();
    if release.starts_with("nightly") && !origin.ends_with("-nightly") {
        origin.push_str("-nightly");
    }
    let channel = Channel::parse(release);
    let release = if release.starts_with(|c: char| c.is_ascii_digit()) {
        format!("v{release}")
    } else {
        release.to_owned()
    };
    Ok(ToolchainName::Remote(Remote {
        origin,
        release,
        channel,
    }))
}

/// Parse a name that elan wrote, as elan's `ToolchainDesc::from_resolved_str`
/// does.
///
/// elan reads the overrides in `settings.toml` and the directory names in
/// `~/.elan/toolchains` this way. There is no path check, no lookup of linked
/// toolchains, no default origin and no channel. So `stable` is the local
/// toolchain `stable`, and `leanprover/lean4:stable` is the release with the
/// tag `stable`.
pub fn parse_resolved(name: &str) -> Result<ToolchainName, NameError> {
    if name.starts_with('/') {
        return Ok(ToolchainName::Path(PathBuf::from(name)));
    }
    match match_grammar(name) {
        Some((Some(origin), release)) => Ok(ToolchainName::Remote(Remote {
            origin: origin.to_owned(),
            release: release.to_owned(),
            channel: None,
        })),
        Some((None, name)) => Ok(ToolchainName::Local(name.to_owned())),
        None if name.is_empty() => Err(NameError::Empty),
        None => Err(NameError::Invalid(name.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        lean_dirs: Vec<PathBuf>,
        linked: Vec<&'static str>,
    }

    impl Lookup for Fake {
        fn has_lean(&self, dir: &Path) -> bool {
            self.lean_dirs.iter().any(|d| d == dir)
        }
        fn is_linked(&self, name: &str) -> bool {
            self.linked.contains(&name)
        }
    }

    fn none() -> Fake {
        Fake {
            lean_dirs: vec![],
            linked: vec![],
        }
    }

    fn canonical(name: &str) -> String {
        parse_name(name, Path::new("/p"), &none())
            .unwrap()
            .to_string()
    }

    #[test]
    fn grammar_matches_elan() {
        assert_eq!(
            match_grammar("a-_b/c_d:x-1.2"),
            Some((Some("a-_b/c_d"), "x-1.2"))
        );
        assert_eq!(match_grammar("v4.37.1"), Some((None, "v4.37.1")));
        assert_eq!(match_grammar("x_1"), None);
        assert_eq!(match_grammar("a/b:v1+local"), None);
        assert_eq!(match_grammar("a/b/c:v1"), None);
        assert_eq!(match_grammar("a:v1"), None);
        assert_eq!(match_grammar("a/b:"), None);
        assert_eq!(match_grammar("/b:v1"), None);
        assert_eq!(match_grammar("a/b:c:d"), None);
        assert_eq!(match_grammar("a b"), None);
        assert_eq!(match_grammar("v4.37.1\u{e9}"), None);
    }

    #[test]
    fn examples_from_the_spec() {
        assert_eq!(canonical("v4.37.1"), "leanprover/lean4:v4.37.1");
        assert_eq!(canonical("4.37.1"), "leanprover/lean4:v4.37.1");
        assert_eq!(
            canonical("nightly-2026-12-01"),
            "leanprover/lean4-nightly:nightly-2026-12-01"
        );
        assert_eq!(
            canonical("leanprover/lean4:nightly-2026-12-01"),
            "leanprover/lean4-nightly:nightly-2026-12-01"
        );
        assert_eq!(
            canonical("leanprover/lean4-nightly:nightly-2026-12-01"),
            "leanprover/lean4-nightly:nightly-2026-12-01"
        );
        assert_eq!(
            canonical("leanprover/lean4-pr-releases:pr-release-12345"),
            "leanprover/lean4-pr-releases:pr-release-12345"
        );
    }

    #[test]
    fn channels() {
        let parse = |s| parse_name(s, Path::new("/p"), &none()).unwrap();
        let ToolchainName::Remote(r) = parse("stable") else {
            panic!()
        };
        assert_eq!(r.channel, Some(Channel::Stable));
        assert_eq!(r.origin, "leanprover/lean4");
        let ToolchainName::Remote(r) = parse("nightly") else {
            panic!()
        };
        assert_eq!(r.channel, Some(Channel::Nightly));
        assert_eq!(r.origin, "leanprover/lean4-nightly");
        let ToolchainName::Remote(r) = parse("leanprover-community/mathlib4:lean-toolchain") else {
            panic!()
        };
        assert_eq!(r.channel, Some(Channel::LeanToolchain));
        assert_eq!(r.origin, "leanprover-community/mathlib4");
    }

    #[test]
    fn errors() {
        let parse = |s| parse_name(s, Path::new("/p"), &none());
        assert_eq!(parse(""), Err(NameError::Empty));
        assert_eq!(
            parse("leanprover/lean4:v4.37.1+local"),
            Err(NameError::Invalid("leanprover/lean4:v4.37.1+local".into()))
        );
        assert_eq!(
            parse("./build"),
            Err(NameError::NoLean(PathBuf::from("/p/./build")))
        );
        assert_eq!(
            parse("../lean4"),
            Err(NameError::NoLean(PathBuf::from("/p/../lean4")))
        );
    }

    #[test]
    fn paths_and_links() {
        let fake = Fake {
            lean_dirs: vec![PathBuf::from("/p/stage1"), PathBuf::from("/opt/lean")],
            linked: vec!["my-build"],
        };
        let parse = |s| parse_name(s, Path::new("/p"), &fake).unwrap();
        assert_eq!(parse("stage1"), ToolchainName::Path("/p/stage1".into()));
        assert_eq!(parse("/opt/lean"), ToolchainName::Path("/opt/lean".into()));
        assert_eq!(parse("my-build"), ToolchainName::Local("my-build".into()));
        // elan looks up the release of a name with an origin too.
        assert_eq!(
            parse("a/b:my-build"),
            ToolchainName::Local("my-build".into())
        );
        assert!(matches!(parse("a/b:other"), ToolchainName::Remote(_)));
        // An absolute path with no bin/lean is an error, as in elan 4.5.
        if cfg!(unix) {
            assert_eq!(
                parse_name("/missing", Path::new("/p"), &fake),
                Err(NameError::NoLean("/missing".into()))
            );
        }
    }

    #[test]
    fn resolved_names_are_not_looked_up() {
        assert_eq!(
            parse_resolved("stable"),
            Ok(ToolchainName::Local("stable".into()))
        );
        assert_eq!(
            parse_resolved("leanprover/lean4:stable"),
            Ok(ToolchainName::Remote(Remote {
                origin: "leanprover/lean4".into(),
                release: "stable".into(),
                channel: None,
            }))
        );
        assert_eq!(
            parse_resolved("leanprover/lean4:4.37.1")
                .unwrap()
                .to_string(),
            "leanprover/lean4:4.37.1"
        );
        assert_eq!(
            parse_resolved("/opt/lean"),
            Ok(ToolchainName::Path("/opt/lean".into()))
        );
        assert_eq!(parse_resolved(""), Err(NameError::Empty));
        assert_eq!(
            parse_resolved("a/b/c:d"),
            Err(NameError::Invalid("a/b/c:d".into()))
        );
    }

    #[test]
    fn an_empty_name_can_name_the_base_directory() {
        let fake = Fake {
            lean_dirs: vec![PathBuf::from("./")],
            linked: vec![],
        };
        assert_eq!(
            parse_name("", Path::new("."), &fake),
            Ok(ToolchainName::Path("./".into()))
        );
    }

    #[test]
    fn dir_names() {
        let ToolchainName::Remote(r) = parse_name("v4.37.1", Path::new("/p"), &none()).unwrap()
        else {
            panic!()
        };
        assert_eq!(r.dir_name(), "leanprover--lean4---v4.37.1");
        assert_eq!(
            from_dir_name("leanprover--lean4---v4.37.1"),
            "leanprover/lean4:v4.37.1"
        );
        assert_eq!(
            dir_name("leanprover/lean4-nightly:nightly-2026-12-20"),
            "leanprover--lean4-nightly---nightly-2026-12-20"
        );
        // The reverse is a best effort, as in elan.
        assert_eq!(dir_name("a--b/c:d"), "a--b--c---d");
        assert_eq!(from_dir_name("a--b--c---d"), "a/b/c:d");
    }
}
