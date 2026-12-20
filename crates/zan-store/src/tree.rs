//! Trees: the sorted list of the entries in one directory hierarchy.
//!
//! The canonical form of a tree has one line for each entry:
//!
//! ```text
//! <kind> SP <path> NUL <object or target> LF
//! ```
//!
//! `kind` is `d` for a directory, `f` for a file, `x` for an executable file
//! and `l` for a symlink. After the NUL, a file has the 64 hex digits of its
//! object, a symlink has its target and a directory has nothing. The lines
//! are sorted by the bytes of the path. The id of a tree is the BLAKE3-256 of
//! its canonical form. The store keeps each tree in this form at
//! `trees-v1/<id>.tree`, so that a tree file can verify itself.

use std::collections::HashSet;
use std::fmt;

use crate::id::{ObjectId, TreeId, parse_hex};

/// What is at a path in a tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Node {
    /// A directory.
    Dir,
    /// A regular file with the bytes of an object.
    File {
        /// The object.
        object: ObjectId,
        /// Whether the file is executable.
        exec: bool,
    },
    /// A symlink. The target is relative and stays inside the tree.
    Symlink {
        /// The target, with `/` separators.
        target: String,
    },
}

/// One entry of a tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Entry {
    /// The path relative to the root of the tree, with `/` separators.
    pub path: String,
    /// What is at the path.
    pub node: Node,
}

impl Entry {
    /// A directory entry.
    pub fn dir(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            node: Node::Dir,
        }
    }

    /// A file entry.
    pub fn file(path: impl Into<String>, object: ObjectId, exec: bool) -> Self {
        Self {
            path: path.into(),
            node: Node::File { object, exec },
        }
    }

    /// A symlink entry.
    pub fn symlink(path: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            node: Node::Symlink {
                target: target.into(),
            },
        }
    }
}

/// A valid tree. The entries are sorted and each one obeys the rules.
#[derive(Clone, PartialEq, Eq)]
pub struct Tree {
    entries: Vec<Entry>,
    id: TreeId,
}

impl fmt::Debug for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tree")
            .field("id", &self.id)
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl Tree {
    /// Make a tree from entries in any order.
    ///
    /// Each path must be relative, with `/` separators and no `.` or `..`
    /// component. The parent of each entry must be a directory entry of the
    /// tree. A symlink target must be relative and must stay inside the
    /// tree.
    pub fn new(mut entries: Vec<Entry>) -> Result<Self, TreeError> {
        entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        check(&entries)?;
        let id = TreeId::of(&encode(&entries));
        Ok(Self { entries, id })
    }

    /// Read a tree from its canonical form. The lines must be sorted.
    pub fn decode(bytes: &[u8]) -> Result<Self, TreeError> {
        let mut entries = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let line = entries.len() + 1;
            let bad = |reason| TreeError {
                line,
                path: String::new(),
                reason,
            };
            let end = rest
                .iter()
                .position(|&b| b == b'\n')
                .ok_or(bad(Reason::Syntax))?;
            let (text, tail) = (&rest[..end], &rest[end + 1..]);
            rest = tail;
            let [kind, b' ', body @ ..] = text else {
                return Err(bad(Reason::Syntax));
            };
            let nul = body
                .iter()
                .position(|&b| b == 0)
                .ok_or(bad(Reason::Syntax))?;
            let path = std::str::from_utf8(&body[..nul]).map_err(|_| bad(Reason::NotUtf8))?;
            let value = std::str::from_utf8(&body[nul + 1..]).map_err(|_| bad(Reason::NotUtf8))?;
            let node = match kind {
                b'd' if value.is_empty() => Node::Dir,
                b'f' | b'x' => Node::File {
                    object: parse_hex(value)
                        .map(ObjectId)
                        .ok_or(bad(Reason::BadObject))?,
                    exec: *kind == b'x',
                },
                b'l' => Node::Symlink {
                    target: value.to_owned(),
                },
                _ => return Err(bad(Reason::Syntax)),
            };
            entries.push(Entry {
                path: path.to_owned(),
                node,
            });
        }
        check(&entries)?;
        Ok(Self {
            entries,
            id: TreeId::of(bytes),
        })
    }

    /// The canonical form.
    pub fn encode(&self) -> Vec<u8> {
        encode(&self.entries)
    }

    /// The id: the BLAKE3-256 of the canonical form.
    pub fn id(&self) -> TreeId {
        self.id
    }

    /// The entries, sorted by path.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the tree has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Find the entry at `path`.
    pub fn get(&self, path: &str) -> Option<&Entry> {
        self.entries
            .binary_search_by(|e| e.path.as_bytes().cmp(path.as_bytes()))
            .ok()
            .map(|i| &self.entries[i])
    }

    /// The objects of the files, with the execute flag. An object can occur
    /// more than one time.
    pub fn objects(&self) -> impl Iterator<Item = (ObjectId, bool)> + '_ {
        self.entries.iter().filter_map(|e| match e.node {
            Node::File { object, exec } => Some((object, exec)),
            _ => None,
        })
    }
}

fn encode(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.len() * 96);
    for entry in entries {
        let (kind, value) = match &entry.node {
            Node::Dir => (b'd', String::new()),
            Node::File { object, exec } => (if *exec { b'x' } else { b'f' }, object.to_hex()),
            Node::Symlink { target } => (b'l', target.clone()),
        };
        out.push(kind);
        out.push(b' ');
        out.extend_from_slice(entry.path.as_bytes());
        out.push(0);
        out.extend_from_slice(value.as_bytes());
        out.push(b'\n');
    }
    out
}

fn check(entries: &[Entry]) -> Result<(), TreeError> {
    let mut dirs: HashSet<&str> = HashSet::new();
    let mut last: Option<&str> = None;
    for (i, entry) in entries.iter().enumerate() {
        let path = entry.path.as_str();
        let bad = |reason| TreeError {
            line: i + 1,
            path: path.to_owned(),
            reason,
        };
        if let Some(last) = last {
            match last.as_bytes().cmp(path.as_bytes()) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => return Err(bad(Reason::Duplicate)),
                std::cmp::Ordering::Greater => return Err(bad(Reason::NotSorted)),
            }
        }
        last = Some(path);
        check_path(path).map_err(bad)?;
        let parent = path.rsplit_once('/').map(|(parent, _)| parent);
        if let Some(parent) = parent
            && !dirs.contains(parent)
        {
            return Err(bad(Reason::NoParent));
        }
        match &entry.node {
            Node::Dir => {
                dirs.insert(path);
            }
            Node::File { .. } => {}
            Node::Symlink { target } => check_target(parent.unwrap_or(""), target).map_err(bad)?,
        }
    }
    Ok(())
}

/// Check a path of a tree entry.
fn check_path(path: &str) -> Result<(), Reason> {
    if path.is_empty() {
        return Err(Reason::EmptyPath);
    }
    for component in path.split('/') {
        match component {
            "" => return Err(Reason::EmptyComponent),
            "." | ".." => return Err(Reason::DotComponent),
            _ if component.contains(['\0', '\n', '\\']) => return Err(Reason::BadChar),
            _ => {}
        }
    }
    Ok(())
}

/// Check that a symlink target in `dir` stays inside the tree. The check is
/// on the text of the target only, as the tree does not know what a target
/// points to before the tree is on disk.
fn check_target(dir: &str, target: &str) -> Result<(), Reason> {
    if target.is_empty() || target.contains(['\0', '\n', '\\']) {
        return Err(Reason::BadTarget);
    }
    if target.starts_with('/') {
        return Err(Reason::AbsoluteTarget);
    }
    let mut depth = if dir.is_empty() {
        0
    } else {
        dir.split('/').count()
    };
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => depth = depth.checked_sub(1).ok_or(Reason::EscapingTarget)?,
            _ => depth += 1,
        }
    }
    Ok(())
}

/// Why a tree is not valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reason {
    /// A line does not have the canonical form.
    Syntax,
    /// A path or a target is not UTF-8.
    NotUtf8,
    /// A file line does not have 64 lowercase hex digits.
    BadObject,
    /// The lines are not sorted by path.
    NotSorted,
    /// Two entries have the same path.
    Duplicate,
    /// The path is empty.
    EmptyPath,
    /// The path has an empty component, or it starts or ends with `/`.
    EmptyComponent,
    /// The path has a `.` or `..` component.
    DotComponent,
    /// The path has a NUL, a line feed or a backslash.
    BadChar,
    /// The parent of the entry is not a directory entry of the tree.
    NoParent,
    /// The symlink target is empty, or it has a NUL, a line feed or a
    /// backslash.
    BadTarget,
    /// The symlink target is an absolute path.
    AbsoluteTarget,
    /// The symlink target goes above the root of the tree.
    EscapingTarget,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Reason::Syntax => "the line does not have the canonical form",
            Reason::NotUtf8 => "the line is not UTF-8",
            Reason::BadObject => "the object is not 64 lowercase hex digits",
            Reason::NotSorted => "the entries are not sorted",
            Reason::Duplicate => "two entries have this path",
            Reason::EmptyPath => "the path is empty",
            Reason::EmptyComponent => "the path has an empty component",
            Reason::DotComponent => "the path has a `.` or `..` component",
            Reason::BadChar => "the path has a NUL, a line feed or a backslash",
            Reason::NoParent => "the parent directory is not in the tree",
            Reason::BadTarget => "the symlink target is empty or has a bad character",
            Reason::AbsoluteTarget => "the symlink target is an absolute path",
            Reason::EscapingTarget => "the symlink target goes above the root of the tree",
        })
    }
}

/// A tree that is not valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeError {
    /// The number of the entry, from 1.
    pub line: usize,
    /// The path of the entry, if zan could read it.
    pub path: String,
    /// Why the entry is not valid.
    pub reason: Reason,
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            write!(f, "entry {} of the tree: {}", self.line, self.reason)
        } else {
            write!(
                f,
                "entry {} of the tree (`{}`): {}",
                self.line, self.path, self.reason
            )
        }
    }
}

impl std::error::Error for TreeError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(n: u8) -> ObjectId {
        ObjectId([n; 32])
    }

    fn reason(entries: Vec<Entry>) -> Reason {
        Tree::new(entries).unwrap_err().reason
    }

    #[test]
    fn canonical_form() {
        let tree = Tree::new(vec![
            Entry::file("bin/lean", obj(1), true),
            Entry::dir("bin"),
            Entry::symlink("lib/link", "../bin/lean"),
            Entry::dir("lib"),
            Entry::file("a-b", obj(2), false),
        ])
        .unwrap();
        let ones = "01".repeat(32);
        let twos = "02".repeat(32);
        let want = format!(
            "f a-b\0{twos}\nd bin\0\nx bin/lean\0{ones}\nd lib\0\nl lib/link\0../bin/lean\n"
        );
        assert_eq!(String::from_utf8(tree.encode()).unwrap(), want);
        assert_eq!(tree.id(), TreeId::of(want.as_bytes()));
        let back = Tree::decode(want.as_bytes()).unwrap();
        assert_eq!(back, tree);
        assert_eq!(
            back.get("bin/lean"),
            Some(&Entry::file("bin/lean", obj(1), true))
        );
        assert_eq!(back.get("bin/lake"), None);
        assert_eq!(back.objects().count(), 2);
    }

    #[test]
    fn empty_tree() {
        let tree = Tree::new(vec![]).unwrap();
        assert!(tree.is_empty());
        assert_eq!(tree.id(), TreeId::of(b""));
        assert_eq!(Tree::decode(b"").unwrap(), tree);
    }

    #[test]
    fn bad_paths() {
        let cases = [
            ("", Reason::EmptyPath),
            ("/etc", Reason::EmptyComponent),
            ("a//b", Reason::EmptyComponent),
            ("a/", Reason::EmptyComponent),
            (".", Reason::DotComponent),
            ("..", Reason::DotComponent),
            ("a\\b", Reason::BadChar),
            ("a\nb", Reason::BadChar),
        ];
        for (path, want) in cases {
            assert_eq!(
                reason(vec![Entry::file(path, obj(0), false)]),
                want,
                "{path:?}"
            );
        }
        assert_eq!(
            reason(vec![Entry::dir("a"), Entry::dir("a/../b")]),
            Reason::DotComponent
        );
    }

    #[test]
    fn structure() {
        assert_eq!(
            reason(vec![Entry::file("a/b", obj(0), false)]),
            Reason::NoParent
        );
        assert_eq!(
            reason(vec![
                Entry::file("a", obj(0), false),
                Entry::file("a/b", obj(0), false)
            ]),
            Reason::NoParent
        );
        assert_eq!(
            reason(vec![Entry::dir("a"), Entry::file("a", obj(0), false)]),
            Reason::Duplicate
        );
    }

    #[test]
    fn symlink_targets() {
        let link = |path: &str, target: &str| {
            Tree::new(vec![
                Entry::dir("a"),
                Entry::dir("a/b"),
                Entry::symlink(path, target),
            ])
            .map(|_| ())
            .map_err(|e| e.reason)
        };
        assert_eq!(link("a/b/c", "../../x"), Ok(()));
        assert_eq!(link("a/b/c", "./d/../../e"), Ok(()));
        assert_eq!(link("a/b/c", "../../../x"), Err(Reason::EscapingTarget));
        assert_eq!(link("c", "a/../../x"), Err(Reason::EscapingTarget));
        assert_eq!(link("c", "/etc/passwd"), Err(Reason::AbsoluteTarget));
        assert_eq!(link("c", ""), Err(Reason::BadTarget));
        assert_eq!(link("c", "a\\b"), Err(Reason::BadTarget));
    }

    #[test]
    fn decode_errors() {
        let cases: [(&[u8], Reason); 8] = [
            (b"d a\0", Reason::Syntax),
            (b"da\0\n", Reason::Syntax),
            (b"d a\n", Reason::Syntax),
            (b"q a\0\n", Reason::Syntax),
            (b"d a\0x\n", Reason::Syntax),
            (b"f a\0abc\n", Reason::BadObject),
            (b"d \xff\0\n", Reason::NotUtf8),
            (b"d b\0\nd a\0\n", Reason::NotSorted),
        ];
        for (bytes, want) in cases {
            assert_eq!(Tree::decode(bytes).unwrap_err().reason, want, "{bytes:?}");
        }
        let upper = format!("f a\0{}\n", "0A".repeat(32));
        assert_eq!(
            Tree::decode(upper.as_bytes()).unwrap_err().reason,
            Reason::BadObject
        );
        let err = Tree::decode(b"d a\0\nd a\0\n").unwrap_err();
        assert_eq!((err.line, err.reason), (2, Reason::Duplicate));
        assert_eq!(
            err.to_string(),
            "entry 2 of the tree (`a`): two entries have this path"
        );
    }
}
