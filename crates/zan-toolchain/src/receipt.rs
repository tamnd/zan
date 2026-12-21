//! The receipt of an installed toolchain.

use std::fs;
use std::io;
use std::path::Path;

use zan_store::TreeId;

/// The name of the receipt file in the directory of a toolchain.
pub const RECEIPT: &str = ".zan-toolchain";

/// What zan wrote about a toolchain when it installed it.
///
/// The file is text, one field on each line:
///
/// ```text
/// zan-toolchain 1
/// name leanprover/lean4:v4.37.1
/// tree d085776a...
/// files 17924
/// bytes 3484985473
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// The canonical toolchain name.
    pub name: String,
    /// The tree of the toolchain directory, without the receipt.
    pub tree: TreeId,
    /// The number of regular files.
    pub files: u64,
    /// The sum of the file sizes in bytes.
    pub bytes: u64,
}

impl Receipt {
    const HEADER: &str = "zan-toolchain 1";

    /// The text form of the receipt.
    pub fn encode(&self) -> String {
        format!(
            "{}\nname {}\ntree {}\nfiles {}\nbytes {}\n",
            Self::HEADER,
            self.name,
            self.tree.to_hex(),
            self.files,
            self.bytes
        )
    }

    /// Parse the text form. Unknown fields are skipped, so that a newer zan
    /// can add fields.
    pub fn decode(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != Self::HEADER {
            return None;
        }
        let (mut name, mut tree, mut files, mut bytes) = (None, None, None, None);
        for line in lines {
            let (key, value) = line.split_once(' ')?;
            match key {
                "name" => name = Some(value.to_owned()),
                "tree" => tree = value.parse().ok(),
                "files" => files = value.parse().ok(),
                "bytes" => bytes = value.parse().ok(),
                _ => {}
            }
        }
        Some(Self {
            name: name?,
            tree: tree?,
            files: files?,
            bytes: bytes?,
        })
    }

    /// Read the receipt of the toolchain in `dir`.
    pub fn read(dir: &Path) -> io::Result<Option<Self>> {
        match fs::read_to_string(dir.join(RECEIPT)) {
            Ok(text) => Ok(Self::decode(&text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let receipt = Receipt {
            name: "leanprover/lean4:v4.37.1".into(),
            tree: TreeId([7; 32]),
            files: 3,
            bytes: 12,
        };
        let text = receipt.encode();
        assert!(text.starts_with("zan-toolchain 1\nname leanprover/lean4:v4.37.1\ntree 0707"));
        assert_eq!(Receipt::decode(&text), Some(receipt.clone()));
        let newer = format!("{text}signature x\n");
        assert_eq!(Receipt::decode(&newer), Some(receipt));
        assert_eq!(Receipt::decode("zan-toolchain 2\n"), None);
        assert_eq!(Receipt::decode("zan-toolchain 1\nname x\n"), None);
    }
}
