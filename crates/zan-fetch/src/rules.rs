//! The path rules for archive entries.
//!
//! A [`Checker`] sees each entry header in order and decides if zan can
//! write it. It strips the top-level directory, checks each component,
//! rejects duplicates and collisions, and makes sure that no entry goes
//! through a symlink and that no symlink points outside the root.
//!
//! The rules do not depend on the platform, except for case and Unicode
//! collisions, which apply only on case-insensitive file systems.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use unicode_normalization::UnicodeNormalization;

use crate::tar::{Header, Kind};

/// The maximum number of symlinks that one resolution can follow.
pub const MAX_SYMLINK_HOPS: usize = 40;

/// Why an entry is not safe.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reason {
    /// The path starts with `/`.
    Absolute,
    /// The path has an empty component, for example `a//b`.
    EmptyComponent,
    /// The path has a `.` or `..` component.
    DotComponent,
    /// The path has a backslash.
    Backslash,
    /// The path has a `:`, for a drive or an NTFS data stream.
    Colon,
    /// A component ends with a dot or a space.
    TrailingDotOrSpace,
    /// A component is a reserved device name on Windows.
    Reserved,
    /// A component looks like a Windows 8.3 short name.
    ShortName,
    /// The entry is under a second top-level directory. The value is the first one.
    SecondTop(String),
    /// The entry is not a directory, but it is at the root of the archive.
    NotDirectoryAtRoot,
    /// Two entries have the same path.
    Duplicate,
    /// The path is the same as an earlier path after case folding and NFC.
    Collision(String),
    /// The entry goes through a symlink. The value is the symlink path.
    ThroughSymlink(String),
    /// The entry goes through a path that is not a directory.
    NotADirectory(String),
    /// The symlink target is absolute.
    SymlinkAbsolute,
    /// The symlink target has a backslash or a `:`.
    SymlinkBadTarget,
    /// The symlink target is outside the root.
    SymlinkEscape,
    /// The symlinks form a loop or a chain that is too long.
    SymlinkLoop,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Absolute => f.write_str("the path is absolute"),
            Reason::EmptyComponent => f.write_str("the path has an empty component"),
            Reason::DotComponent => f.write_str("the path has a `.` or `..` component"),
            Reason::Backslash => f.write_str("the path has a backslash"),
            Reason::Colon => f.write_str("the path has a `:`"),
            Reason::TrailingDotOrSpace => {
                f.write_str("a path component ends with a dot or a space")
            }
            Reason::Reserved => f.write_str("a path component is a reserved name on Windows"),
            Reason::ShortName => f.write_str("a path component looks like a Windows short name"),
            Reason::SecondTop(first) => write!(
                f,
                "the entry is not under the top-level directory `{first}`"
            ),
            Reason::NotDirectoryAtRoot => {
                f.write_str("the entry is at the root, and it is not a directory")
            }
            Reason::Duplicate => f.write_str("the archive has this path two times"),
            Reason::Collision(other) => write!(
                f,
                "the path is the same as `{other}` on a case-insensitive file system"
            ),
            Reason::ThroughSymlink(link) => {
                write!(f, "the entry goes through the symlink `{link}`")
            }
            Reason::NotADirectory(path) => {
                write!(
                    f,
                    "the entry goes through `{path}`, and it is not a directory"
                )
            }
            Reason::SymlinkAbsolute => f.write_str("the symlink target is absolute"),
            Reason::SymlinkBadTarget => f.write_str("the symlink target has a backslash or a `:`"),
            Reason::SymlinkEscape => f.write_str("the symlink target is outside the archive root"),
            Reason::SymlinkLoop => {
                f.write_str("the symlinks form a loop or a chain that is too long")
            }
        }
    }
}

/// An entry that zan does not write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsafe {
    /// The path of the entry, as it is in the archive.
    pub path: String,
    /// Why the entry is not safe.
    pub reason: Reason,
}

impl fmt::Display for Unsafe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the archive entry `{}` is not safe: {}",
            self.path, self.reason
        )
    }
}

impl std::error::Error for Unsafe {}

/// Check one path component.
pub fn check_component(component: &str) -> Result<(), Reason> {
    if component.is_empty() {
        return Err(Reason::EmptyComponent);
    }
    if component == "." || component == ".." {
        return Err(Reason::DotComponent);
    }
    if component.contains('\\') {
        return Err(Reason::Backslash);
    }
    if component.contains(':') {
        return Err(Reason::Colon);
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Err(Reason::TrailingDotOrSpace);
    }
    if is_reserved(component) {
        return Err(Reason::Reserved);
    }
    if is_short_name(component) {
        return Err(Reason::ShortName);
    }
    Ok(())
}

/// Tell if a component is a reserved device name on Windows, with or
/// without an extension.
pub fn is_reserved(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component).as_bytes();
    match stem.len() {
        3 => ["CON", "PRN", "AUX", "NUL"]
            .iter()
            .any(|name| stem.eq_ignore_ascii_case(name.as_bytes())),
        4 => {
            (stem[..3].eq_ignore_ascii_case(b"COM") || stem[..3].eq_ignore_ascii_case(b"LPT"))
                && (b'1'..=b'9').contains(&stem[3])
        }
        _ => false,
    }
}

/// Tell if a component matches `^[^~]{1,6}~\d+(\..{0,3})?$`, the form of a
/// Windows 8.3 short name such as `PROGRA~1`.
pub fn is_short_name(component: &str) -> bool {
    let Some(tilde) = component.find('~') else {
        return false;
    };
    let head = component[..tilde].chars().count();
    if !(1..=6).contains(&head) {
        return false;
    }
    let rest = &component[tilde + 1..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let tail = &rest[digits..];
    tail.is_empty()
        || tail
            .strip_prefix('.')
            .is_some_and(|ext| ext.chars().count() <= 3)
}

/// The state of the path rules for one archive.
#[derive(Debug, Default)]
pub struct Checker {
    case_insensitive: bool,
    top: Option<String>,
    /// The key of each accepted path, with its kind and its real path.
    entries: HashMap<String, (Kind, String)>,
    /// The keys of all directories that some entry goes through.
    parents: HashSet<String>,
    /// Each symlink path and its target.
    links: Vec<(String, String)>,
}

impl Checker {
    /// Make a checker. Set `case_insensitive` to reject paths that are the
    /// same after case folding and NFC normalization.
    pub fn new(case_insensitive: bool) -> Self {
        Self {
            case_insensitive,
            ..Self::default()
        }
    }

    /// The top-level directory of the archive, after the first entry.
    pub fn top(&self) -> Option<&str> {
        self.top.as_deref()
    }

    /// The symlinks that were accepted, as (path, target) pairs.
    pub fn symlinks(&self) -> &[(String, String)] {
        &self.links
    }

    /// Check one entry. Returns the path relative to the top-level
    /// directory, or `None` for the top-level directory itself.
    pub fn check(&mut self, header: &Header) -> Result<Option<String>, Unsafe> {
        let fail = |reason| Unsafe {
            path: header.path.clone(),
            reason,
        };
        let mut path = header.path.as_str();
        if path.starts_with('/') {
            return Err(fail(Reason::Absolute));
        }
        if header.kind == Kind::Dir {
            path = path.strip_suffix('/').unwrap_or(path);
        }
        let components: Vec<&str> = path.split('/').collect();
        for component in &components {
            check_component(component).map_err(fail)?;
        }
        let (top, rest) = components
            .split_first()
            .ok_or_else(|| fail(Reason::EmptyComponent))?;
        match &self.top {
            None => self.top = Some((*top).to_owned()),
            Some(first) if first != top => return Err(fail(Reason::SecondTop(first.clone()))),
            Some(_) => {}
        }
        if rest.is_empty() {
            return if header.kind == Kind::Dir {
                Ok(None)
            } else {
                Err(fail(Reason::NotDirectoryAtRoot))
            };
        }

        let mut prefix = String::new();
        for component in &rest[..rest.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            let key = self.key(&prefix);
            match self.entries.get(&key) {
                Some((Kind::File, other)) => {
                    return Err(fail(Reason::NotADirectory(other.clone())));
                }
                Some((Kind::Symlink, other)) => {
                    return Err(fail(Reason::ThroughSymlink(other.clone())));
                }
                _ => {}
            }
            self.parents.insert(key);
        }

        let rel = rest.join("/");
        let key = self.key(&rel);
        if let Some((_, other)) = self.entries.get(&key) {
            return Err(fail(if *other == rel {
                Reason::Duplicate
            } else {
                Reason::Collision(other.clone())
            }));
        }
        if header.kind != Kind::Dir && self.parents.contains(&key) {
            return Err(fail(if header.kind == Kind::Symlink {
                Reason::ThroughSymlink(rel)
            } else {
                Reason::NotADirectory(rel)
            }));
        }
        if header.kind == Kind::Symlink {
            let target = header.link.as_deref().unwrap_or_default();
            check_target(rest.len() - 1, target).map_err(fail)?;
            self.links.push((rel.clone(), target.to_owned()));
        }
        self.entries.insert(key, (header.kind, rel.clone()));
        Ok(Some(rel))
    }

    /// Check the symlinks as a set, after the last entry.
    ///
    /// Each symlink is checked alone when it is seen. A chain of symlinks
    /// can still escape, for example when `a/b/s -> ../..` and
    /// `a/b/l -> s/../x`. This step resolves every symlink through the
    /// others and rejects any resolution that leaves the root.
    pub fn finish(&self) -> Result<(), Unsafe> {
        let targets: HashMap<String, &str> = self
            .links
            .iter()
            .map(|(path, target)| (self.key(path), target.as_str()))
            .collect();
        for (path, target) in &self.links {
            self.resolve(path, target, &targets)
                .map_err(|reason| Unsafe {
                    path: path.clone(),
                    reason,
                })?;
        }
        Ok(())
    }

    fn resolve(
        &self,
        path: &str,
        target: &str,
        targets: &HashMap<String, &str>,
    ) -> Result<(), Reason> {
        let mut stack: Vec<&str> = path.split('/').collect();
        stack.pop();
        let mut queue: VecDeque<&str> = target.split('/').collect();
        let mut hops = 0;
        while let Some(component) = queue.pop_front() {
            match component {
                "" | "." => {}
                ".." => {
                    if stack.pop().is_none() {
                        return Err(Reason::SymlinkEscape);
                    }
                }
                name => {
                    stack.push(name);
                    if let Some(next) = targets.get(&self.key(&stack.join("/"))) {
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err(Reason::SymlinkLoop);
                        }
                        stack.pop();
                        for part in next.split('/').rev() {
                            queue.push_front(part);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn key(&self, path: &str) -> String {
        if self.case_insensitive {
            path.nfc().collect::<String>().to_lowercase()
        } else {
            path.to_owned()
        }
    }
}

/// Check a symlink target lexically. `depth` is the number of directories
/// between the root and the symlink.
fn check_target(depth: usize, target: &str) -> Result<(), Reason> {
    if target.starts_with('/') {
        return Err(Reason::SymlinkAbsolute);
    }
    if target.contains('\\') || target.contains(':') {
        return Err(Reason::SymlinkBadTarget);
    }
    let mut depth = depth;
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => depth = depth.checked_sub(1).ok_or(Reason::SymlinkEscape)?,
            _ => depth += 1,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names() {
        for name in ["CON", "con", "Aux.h", "nul.tar.gz", "COM1", "lpt9.txt"] {
            assert!(is_reserved(name), "{name}");
        }
        for name in ["CONSOLE", "COM0", "COM10", "LPT", "aux_", "a.con"] {
            assert!(!is_reserved(name), "{name}");
        }
    }

    #[test]
    fn short_names() {
        for name in ["PROGRA~1", "a~1", "abcdef~12.txt", "x~3."] {
            assert!(is_short_name(name), "{name}");
        }
        for name in ["abcdefg~1", "~1", "a~", "a~x", "a~1.long", "foo~"] {
            assert!(!is_short_name(name), "{name}");
        }
    }

    #[test]
    fn components() {
        assert_eq!(check_component("lean"), Ok(()));
        assert_eq!(check_component("libLLVM.so.23.1"), Ok(()));
        assert_eq!(check_component(".hidden"), Ok(()));
        assert_eq!(check_component(".."), Err(Reason::DotComponent));
        assert_eq!(check_component("a:b"), Err(Reason::Colon));
        assert_eq!(check_component("a "), Err(Reason::TrailingDotOrSpace));
    }

    #[test]
    fn lexical_targets() {
        assert_eq!(check_target(1, "../lib2/libfoo.so"), Ok(()));
        assert_eq!(check_target(0, "../x"), Err(Reason::SymlinkEscape));
        assert_eq!(check_target(2, "a/../../.."), Ok(()));
        assert_eq!(check_target(1, "a/../../.."), Err(Reason::SymlinkEscape));
        assert_eq!(check_target(0, "/etc"), Err(Reason::SymlinkAbsolute));
    }
}
