//! The hash that Nix gives a directory: the SHA-256 of its NAR, the archive
//! format of Nix. Nix checks the output of a download against this hash, so
//! `zan export nix` must know it before Nix runs.
//!
//! A NAR has the names, the contents, the targets of the links, and one bit
//! that says if a file is a program. It has no times and no owners. See
//! "Nix Archive (NAR) format" in the manual of Nix.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use zan_fetch::{HashingWriter, Sha256};

/// A file or a directory that is not in one place yet.
#[derive(Debug)]
pub(super) enum Node {
    /// A directory with these entries.
    Dir(BTreeMap<OsString, Node>),
    /// A file with this text.
    Text(String),
    /// A copy of a file or of a directory on the disk.
    Path(PathBuf),
}

/// The SHA-256 of the NAR of `node`.
pub(super) fn hash(node: &Node) -> io::Result<Sha256> {
    let mut nar = Nar(HashingWriter::default());
    nar.text("nix-archive-1")?;
    nar.node(node)?;
    Ok(nar.0.finish())
}

struct Nar<W>(W);

impl<W: Write> Nar<W> {
    /// Each part has its length in front, and zeros up to a multiple of 8.
    fn pad(&mut self, len: u64) -> io::Result<()> {
        let rest = usize::try_from(len % 8).unwrap_or(0);
        self.0.write_all(&[0; 8][..(8 - rest) % 8])
    }

    fn bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let len = bytes.len() as u64;
        self.0.write_all(&len.to_le_bytes())?;
        self.0.write_all(bytes)?;
        self.pad(len)
    }

    fn text(&mut self, text: &str) -> io::Result<()> {
        self.bytes(text.as_bytes())
    }

    fn texts(&mut self, texts: &[&str]) -> io::Result<()> {
        texts.iter().try_for_each(|text| self.text(text))
    }

    fn node(&mut self, node: &Node) -> io::Result<()> {
        match node {
            Node::Dir(entries) => {
                self.texts(&["(", "type", "directory"])?;
                // The names are in the order of their bytes, as in a NAR.
                for (name, node) in entries {
                    self.entry(name.as_encoded_bytes(), |nar| nar.node(node))?;
                }
                self.text(")")
            }
            Node::Text(text) => self.texts(&["(", "type", "regular", "contents", text, ")"]),
            Node::Path(path) => self.path(path),
        }
    }

    fn entry(
        &mut self,
        name: &[u8],
        node: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> io::Result<()> {
        self.texts(&["entry", "(", "name"])?;
        self.bytes(name)?;
        self.text("node")?;
        node(self)?;
        self.text(")")
    }

    fn path(&mut self, path: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if meta.is_symlink() {
            self.texts(&["(", "type", "symlink", "target"])?;
            self.bytes(fs::read_link(path)?.as_os_str().as_encoded_bytes())?;
            return self.text(")");
        }
        if meta.is_dir() {
            let mut names = fs::read_dir(path)?
                .map(|entry| Ok(entry?.file_name()))
                .collect::<io::Result<Vec<OsString>>>()?;
            names.sort_unstable();
            self.texts(&["(", "type", "directory"])?;
            for name in names {
                self.entry(name.as_encoded_bytes(), |nar| nar.path(&path.join(&name)))?;
            }
            return self.text(")");
        }
        self.texts(&["(", "type", "regular"])?;
        if is_program(&meta) {
            self.texts(&["executable", ""])?;
        }
        self.text("contents")?;
        let len = meta.len();
        self.0.write_all(&len.to_le_bytes())?;
        let read = io::copy(&mut File::open(path)?, &mut self.0)?;
        if read != len {
            let text = format!("`{}` changed while zan read it", path.display());
            return Err(io::Error::other(text));
        }
        self.pad(len)?;
        self.text(")")
    }
}

#[cfg(unix)]
fn is_program(meta: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_program(_: &Metadata) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    /// The bytes of the NAR of a file with one letter, by hand from the
    /// description of the format.
    #[test]
    fn a_file_has_the_bytes_of_the_format() {
        let mut nar = Nar(Vec::new());
        nar.node(&Node::Text("x".into())).unwrap();
        let mut wanted = Vec::new();
        for (len, text) in [
            (1u8, "(\0\0\0\0\0\0\0"),
            (4, "type\0\0\0\0"),
            (7, "regular\0"),
            (8, "contents"),
            (1, "x\0\0\0\0\0\0\0"),
            (1, ")\0\0\0\0\0\0\0"),
        ] {
            wanted.extend([len, 0, 0, 0, 0, 0, 0, 0]);
            wanted.extend(text.as_bytes());
        }
        assert_eq!(nar.0, wanted);
    }

    /// A tree in memory and the same tree on the disk have one hash.
    #[test]
    fn a_copy_has_the_hash_of_the_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("b")).unwrap();
        fs::write(root.join("b/x"), "text").unwrap();
        fs::write(root.join("a-b"), "").unwrap();
        fs::write(root.join("a"), "12345678").unwrap();
        let dir = |entries: Vec<(&str, Node)>| {
            Node::Dir(entries.into_iter().map(|(n, e)| (n.into(), e)).collect())
        };
        let tree = dir(vec![
            ("b", dir(vec![("x", Node::Text("text".into()))])),
            ("a-b", Node::Text(String::new())),
            ("a", Node::Path(root.join("a"))),
        ]);
        let on_disk = || hash(&Node::Path(root.to_path_buf())).unwrap();
        let first = on_disk();
        assert_eq!(hash(&tree).unwrap(), first);

        // The bit of a program and a link count.
        fs::set_permissions(root.join("a"), fs::Permissions::from_mode(0o755)).unwrap();
        let program = on_disk();
        assert_ne!(program, first);
        fs::remove_file(root.join("a-b")).unwrap();
        symlink("a", root.join("a-b")).unwrap();
        assert_ne!(on_disk(), program);
    }
}
