//! Artifact names: `<hash>.<ext>`.

use std::fmt;

use zan_hash::Hash;

/// An artifact that a mapping names: its Lake content hash and its file
/// extension. Lake stores it as `artifacts/<hash>.<ext>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ArtifactDescr {
    /// The Lake hash of the bytes.
    pub hash: Hash,
    /// The file extension, without the dot. It can be empty.
    pub ext: String,
}

impl ArtifactDescr {
    /// An artifact with the extension `art`. Lake uses it for an output
    /// that is a number in the mappings.
    pub fn art(hash: Hash) -> Self {
        Self {
            hash,
            ext: "art".to_owned(),
        }
    }

    /// Read a name such as `f1f716bdaba9f17a.olean`, as Lake's
    /// `ArtifactDescr.ofFilePath?` does. The hash is the text before the
    /// first dot. It must be 16 hex digits.
    ///
    /// zan also refuses an extension that holds `/`, `\`, `:` or a NUL,
    /// because the name becomes a path.
    ///
    /// ```
    /// use zan_cache_lake::ArtifactDescr;
    ///
    /// let a = ArtifactDescr::parse("f1f716bdaba9f17a.olean.server").unwrap();
    /// assert_eq!(a.ext, "olean.server");
    /// assert_eq!(a.file_name(), "f1f716bdaba9f17a.olean.server");
    /// assert!(ArtifactDescr::parse("main.olean").is_err());
    /// ```
    pub fn parse(name: &str) -> Result<Self, String> {
        let (prefix, ext) = name.split_once('.').unwrap_or((name, ""));
        let hash = Hash::parse_hex(prefix)
            .ok_or_else(|| "expected artifact file name to be a content hash".to_owned())?;
        if ext.contains(['/', '\\', ':', '\0']) {
            return Err(format!(
                "the file extension of `{name}` is not safe in a path"
            ));
        }
        Ok(Self {
            hash,
            ext: ext.to_owned(),
        })
    }

    /// The file name in `artifacts/`: `<hash>.<ext>`, or `<hash>` when the
    /// extension is empty.
    pub fn file_name(&self) -> String {
        if self.ext.is_empty() {
            self.hash.to_string()
        } else {
            format!("{}.{}", self.hash, self.ext)
        }
    }

    /// Whether the extension is plain: empty, or ASCII letters, digits and
    /// the characters `.`, `_`, `-` and `+`, with no `..` and no `.` at the
    /// start or the end. Each extension that Lake makes is plain.
    ///
    /// A staging directory can come from another job, so zan copies only
    /// artifacts with a plain extension to and from it. Lake accepts more.
    ///
    /// ```
    /// use zan_cache_lake::ArtifactDescr;
    ///
    /// assert!(ArtifactDescr::parse("f1f716bdaba9f17a.olean.server").unwrap().is_plain());
    /// assert!(ArtifactDescr::parse("f1f716bdaba9f17a").unwrap().is_plain());
    /// assert!(!ArtifactDescr::parse("f1f716bdaba9f17a..olean").unwrap().is_plain());
    /// ```
    pub fn is_plain(&self) -> bool {
        let ext = self.ext.as_str();
        ext.is_empty()
            || (ext
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
                && !ext.contains("..")
                && !ext.starts_with('.')
                && !ext.ends_with('.'))
    }

    /// Whether Lake makes the file executable when it restores it. Lake
    /// does that for executables, and their extension is the extension of
    /// executables on the host: empty on Unix and `exe` on Windows.
    pub fn is_exec(&self) -> bool {
        self.ext == std::env::consts::EXE_EXTENSION
    }
}

impl fmt::Display for ArtifactDescr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.file_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_as_lake_does() {
        // Lake's `isHex` accepts lowercase digits only.
        assert!(ArtifactDescr::parse("267C41449060BEF5.olean").is_err());
        let a = ArtifactDescr::parse("267c41449060bef5.olean").unwrap();
        assert_eq!(a.hash, Hash(0x267c_4144_9060_bef5));
        assert_eq!(a.file_name(), "267c41449060bef5.olean");
        let bare = ArtifactDescr::parse("267c41449060bef5").unwrap();
        assert_eq!(bare.ext, "");
        assert_eq!(bare.file_name(), "267c41449060bef5");
        assert_eq!(bare.is_exec(), cfg!(not(windows)));
        let dots = ArtifactDescr::parse("267c41449060bef5..x.").unwrap();
        assert_eq!(dots.ext, ".x.");
    }

    #[test]
    fn refuses_bad_names() {
        for name in [
            "",
            ".olean",
            "267c41449060bef.olean",
            "267c41449060bef5a.olean",
            "267c41449060beg5.olean",
            "267c41449060bef5./x",
            "267c41449060bef5.a\\b",
            "267c41449060bef5.c:d",
            "267c41449060bef5.e\0",
        ] {
            assert!(ArtifactDescr::parse(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn plain_extensions() {
        for ext in [
            "",
            "olean",
            "ilean",
            "c",
            "o",
            "ir",
            "art",
            "ltar",
            "dylib",
            "so",
            "a",
            "exe",
            "olean.server",
            "olean.private",
            "ir.sig",
            "x_y-z+1",
        ] {
            let name = if ext.is_empty() {
                "267c41449060bef5".to_owned()
            } else {
                format!("267c41449060bef5.{ext}")
            };
            assert!(ArtifactDescr::parse(&name).unwrap().is_plain(), "{name}");
        }
        for ext in [
            ".", "..", ".olean", "olean.", "a..b", "a b", "a*b", "é", "a\nb", "a%2f",
        ] {
            let name = format!("267c41449060bef5.{ext}");
            assert!(!ArtifactDescr::parse(&name).unwrap().is_plain(), "{name:?}");
        }
    }
}
